//! Loopback Game Mode table server bridging [`GameTableSteward`] onto remote
//! `league-tui --join` (Human) and `league-relay --join` (disclosed `SEAT_AI_SYNDICATE`) clients.
//!
//! Enforces `.league/` Ed25519 authentication per seat, `TurnPacePreset::SeasonMode` (12h) and
//! `TurnPacePreset::LiveClub` (10m) turn timers with early advance when all seats submit,
//! `RegentDoctrine` + `DelegateSet` settlement when a seat times out, and per-seat isolated
//! [`RemoteSeatObservationEnvelope`] + opt-in transcript sources.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use league_core::{
    OrderReveal, RevealSalt, SealedOrderBundle, SeasonReplayLog, Seat, Turn, TurnPhase,
    compute_order_commitment,
};
use league_ledger::client::Transport;
use league_relay::{
    DeliveredWhisper, REMOTE_JOIN_DOMAIN_TAG, REMOTE_MARKET_ACTION_DOMAIN_TAG,
    REMOTE_TURN_BUNDLE_DOMAIN_TAG, RemoteTableInfo, RemoteTranscriptSource, SeatSessionPubkey,
    SignedJoinRequest, SignedMarketActionRequest, SignedTurnSubmissionRequest, SubRoundTickRelease,
    TranscriptRawEntry, WhisperRelayCoordinator, WhisperTableConfig, delivered_to_received_view,
    ed25519_pubkey_hex_from_secret, format_intent_header_summary, remote_join_signing_bytes,
    remote_market_action_signing_bytes, remote_turn_bundle_signing_bytes,
    verify_ed25519_domain_signature,
};
use league_seat_types::{
    CommodityDisplayMap, EndOfSeasonData, LedgerProofView, RegentTimeoutRecord,
    RemoteTableSnapshot, TableMode, TurnClockDisplay, TurnPacePreset, WhisperInboxSnapshot,
};

use crate::error::StewardError;
use crate::steward::{GameTableSteward, SeasonSettlementReport};

/// Configuration for hosting a remote `--join` Game Mode table over loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StewardTableConfig {
    /// Validator `network_id` (`21337` standalone, `1` Testnet) stamped in [`LedgerProofView`].
    pub network_id: u32,
    /// Active turn-pace preset (`SeasonMode` = 12h turns, `LiveClub` = 10m turns).
    pub preset: TurnPacePreset,
    /// Logical clock scale multiplier (`1` real time; `> 1` compresses wall-clock wait in tests).
    pub clock_scale: u32,
    /// Optional generated commodity display map for human-friendly UI labels.
    pub commodities: Option<CommodityDisplayMap>,
}

/// Stateful coordinator multiplexing remote `--join` seats over a live [`GameTableSteward`].
pub struct StewardTableCoordinator<'a, T: Transport, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    steward: GameTableSteward<'a, T>,
    config: StewardTableConfig,
    beacon_provider: B,
    whisper_coord: WhisperRelayCoordinator,
    delivered_whispers: BTreeMap<u8, Vec<DeliveredWhisper>>,
    whisper_history: Vec<TranscriptRawEntry>,
    registered_pubkeys: BTreeMap<u8, String>,
    initial_seat_identities: Vec<league_core::SeatIdentity>,
    market_seqs: BTreeMap<u8, u64>,
    turn_opened_at: Instant,
    turn_bundles: BTreeMap<u8, SealedOrderBundle>,
    early_advanced_turns: Vec<u8>,
    regent_timeout_turns: Vec<RegentTimeoutRecord>,
    completed: Option<(SeasonSettlementReport, Vec<u8>, EndOfSeasonData)>,
}

impl<'a, T: Transport, B> StewardTableCoordinator<'a, T, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    /// Wraps `steward` and initializes Ed25519 whisper & remote-join coordination.
    pub fn new(
        steward: GameTableSteward<'a, T>,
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
        let whisper_coord = WhisperRelayCoordinator::new(whisper_cfg, steward.turn().max(1), 1)
            .map_err(|e| StewardError::Protocol(format!("whisper init failed: {e}")))?;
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
            whisper_coord,
            delivered_whispers: BTreeMap::new(),
            whisper_history: Vec::new(),
            registered_pubkeys: BTreeMap::new(),
            initial_seat_identities,
            market_seqs: BTreeMap::new(),
            turn_opened_at: Instant::now(),
            turn_bundles: BTreeMap::new(),
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            completed: None,
        })
    }

    /// Borrows the underlying [`GameTableSteward`].
    #[must_use]
    pub const fn steward(&self) -> &GameTableSteward<'a, T> {
        &self.steward
    }

    /// Mutably borrows the underlying [`GameTableSteward`].
    pub fn steward_mut(&mut self) -> &mut GameTableSteward<'a, T> {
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

    /// Current scaled remaining seconds under [`TurnPacePreset`].
    #[must_use]
    pub fn remaining_turn_secs(&self) -> u16 {
        if self.completed.is_some() || self.steward.phase() != TurnPhase::TalkAndMarket {
            return 0;
        }
        let budget = self.config.preset.turn_secs();
        if self.registered_pubkeys.len() < usize::from(self.steward.seat_count()) {
            return budget;
        }
        let scaled_elapsed = (self.turn_opened_at.elapsed().as_secs_f64()
            * f64::from(self.config.clock_scale))
        .floor();
        let elapsed_u16 = if scaled_elapsed >= f64::from(u16::MAX) {
            u16::MAX
        } else if scaled_elapsed <= 0.0 {
            0
        } else {
            scaled_elapsed as u16
        };
        budget.saturating_sub(elapsed_u16)
    }

    /// Checks whether the scaled turn timer expired and, if so, settles the turn with
    /// `RegentDoctrine` delegation for non-submitting seats.
    pub fn check_clock_and_maybe_advance(&mut self) -> Result<bool, StewardError> {
        if self.completed.is_some() || self.steward.phase() != TurnPhase::TalkAndMarket {
            return Ok(false);
        }
        if self.turn_bundles.len() >= usize::from(self.steward.seat_count()) {
            let early = self.remaining_turn_secs() > 0;
            self.settle_active_turn(false, early)?;
            return Ok(true);
        }
        if self.registered_pubkeys.len() >= usize::from(self.steward.seat_count())
            && self.remaining_turn_secs() == 0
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
            || (req.claimed_identity == league_core::SeatIdentity::Human
                && initial_id == league_core::SeatIdentity::Human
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
            if self.registered_pubkeys.len() == usize::from(self.steward.seat_count()) {
                self.turn_opened_at = Instant::now();
            }
        }

        self.snapshot_for_seat(req.seat)
            .map_err(|e| (500, format!("failed building join snapshot: {e}")))
    }

    /// Applies an Ed25519-signed Phase-1 [`MarketAction`] from a joined seat.
    pub fn handle_market_action(
        &mut self,
        req: &SignedMarketActionRequest,
    ) -> Result<RemoteTableSnapshot, (u16, String)> {
        if let Err(e) = self.check_clock_and_maybe_advance() {
            return Err((500, format!("clock advance failed: {e}")));
        }
        if req.table_id != self.steward.table_id() {
            return Err((400, "table_id mismatch".to_owned()));
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket || req.turn != self.steward.turn() {
            return Err((
                409,
                format!(
                    "turn mismatch: active turn={}, phase={:?}",
                    self.steward.turn(),
                    self.steward.phase()
                ),
            ));
        }
        if req.action.actor_seat() != req.seat {
            return Err((403, "MarketAction actor_seat != signed seat".to_owned()));
        }
        let Some(pubkey_hex) = self.registered_pubkeys.get(&req.seat).cloned() else {
            return Err((401, format!("seat {} has not joined", req.seat)));
        };
        let payload = remote_market_action_signing_bytes(
            req.table_id,
            req.turn,
            req.seat,
            req.seq,
            &req.action,
        )
        .map_err(|e| (400, e.to_string()))?;
        verify_ed25519_domain_signature(
            &pubkey_hex,
            REMOTE_MARKET_ACTION_DOMAIN_TAG,
            &payload,
            &req.signature,
        )
        .map_err(|e| (401, format!("invalid market action signature: {e}")))?;

        let prev_seq = self.market_seqs.get(&req.seat).copied().unwrap_or(0);
        if req.seq == 0 || req.seq <= prev_seq {
            return Err((409, format!("non-monotonic market action seq {}", req.seq)));
        }
        self.steward
            .submit_market_action(req.action.clone())
            .map_err(|e| (422, format!("market action refused: {e}")))?;
        self.market_seqs.insert(req.seat, req.seq);
        self.snapshot_for_seat(req.seat)
            .map_err(|e| (500, format!("snapshot error: {e}")))
    }

    /// Accepts an Ed25519-signed Phase-2 [`SealedOrderBundle`] and triggers early turn settlement
    /// immediately once all seats have submitted.
    pub fn handle_submit_turn(
        &mut self,
        req: &SignedTurnSubmissionRequest,
    ) -> Result<RemoteTableSnapshot, (u16, String)> {
        if let Err(e) = self.check_clock_and_maybe_advance() {
            return Err((500, format!("clock advance failed: {e}")));
        }
        if req.table_id != self.steward.table_id() {
            return Err((400, "table_id mismatch".to_owned()));
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket || req.turn != self.steward.turn() {
            return Err((
                409,
                format!(
                    "turn mismatch: active turn={}, phase={:?}",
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

        if let Some(existing) = self.turn_bundles.get(&req.seat) {
            if *existing != req.bundle {
                return Err((
                    409,
                    format!(
                        "seat {} already submitted conflicting bundle for turn {}",
                        req.seat, req.turn
                    ),
                ));
            }
        } else {
            self.turn_bundles.insert(req.seat, req.bundle.clone());
        }

        if self.turn_bundles.len() >= usize::from(self.steward.seat_count()) {
            let early = self.remaining_turn_secs() > 0;
            self.settle_active_turn(false, early)
                .map_err(|e| (500, format!("turn settlement failed: {e}")))?;
        }

        self.snapshot_for_seat(req.seat)
            .map_err(|e| (500, format!("snapshot error: {e}")))
    }

    /// Ingests an authenticated off-ledger whisper into `WhisperRelayCoordinator`.
    pub fn handle_whisper_submit(&mut self, raw: &serde_json::Value) -> Result<(), (u16, String)> {
        let sender_opt = raw
            .get("sender_seat")
            .and_then(|v| v.as_u64())
            .and_then(|n| u8::try_from(n).ok());
        if let Some(sender) = sender_opt
            && !self.registered_pubkeys.contains_key(&sender)
        {
            return Err((401, format!("sender seat {sender} has not joined")));
        }
        self.whisper_coord
            .ingest_raw_envelope_value(raw)
            .map_err(|drop_rec| (422, format!("whisper dropped: {:?}", drop_rec.reason)))
    }

    /// Releases queued whispers across the current sub-round tick barrier and records them for
    /// optional post-season scrubbed transcript export.
    pub fn handle_whisper_tick(&mut self) -> Result<SubRoundTickRelease, (u16, String)> {
        let release = self
            .whisper_coord
            .release_sub_round()
            .map_err(|e| (409, format!("whisper tick failed: {e}")))?;
        for batch in &release.batches {
            for msg in &batch.messages {
                self.delivered_whispers
                    .entry(batch.recipient_seat)
                    .or_default()
                    .push(msg.clone());
                let (hdr_kind, hdr_summary) = format_intent_header_summary(&msg.header);
                self.whisper_history.push(TranscriptRawEntry {
                    turn: msg.turn,
                    sub_round: msg.sub_round,
                    sender_seat: msg.sender_seat,
                    recipient_seat: Some(msg.recipient_seat),
                    channel: "whisper".to_owned(),
                    header_summary: Some(format!("{hdr_kind}: {hdr_summary}")),
                    text: msg.capped_body.clone(),
                });
            }
        }
        let (turn, sub_round) = self.whisper_coord.active_window();
        self.whisper_coord
            .advance_window(turn, sub_round.saturating_add(1))
            .map_err(|e| (500, format!("whisper advance failed: {e}")))?;
        Ok(release)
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

    fn settle_active_turn(
        &mut self,
        timed_out: bool,
        early_advance: bool,
    ) -> Result<(), StewardError> {
        let turn = self.steward.turn();
        let table_id = self.steward.table_id();
        let seat_count = self.steward.seat_count();

        if self.whisper_coord.pending_count() > 0 {
            let _ = self.handle_whisper_tick();
        } else {
            let _ = self.whisper_coord.release_sub_round();
        }

        let expected_round = self.steward.current_window().expected_drand_round;
        let drand_sig = (self.beacon_provider)(expected_round)?;

        let bundles = std::mem::take(&mut self.turn_bundles);
        let mut submitted_seats = BTreeSet::new();
        self.steward.advance_to_commit()?;
        let mut reveals = Vec::with_capacity(bundles.len());
        for (seat, bundle) in bundles {
            submitted_seats.insert(seat);
            let salt = RevealSalt([seat.wrapping_add(turn).wrapping_add(1).max(1); 32]);
            let preimage = [seat.wrapping_add(turn).wrapping_add(0x21).max(1); 32];
            let reveal = OrderReveal { bundle, salt };
            let commitment = compute_order_commitment(table_id, Turn(turn), Seat(seat), &reveal)?;
            self.steward
                .submit_seat_commit_via_xrpld(seat, commitment, preimage)?;
            reveals.push((seat, reveal));
        }

        self.steward.advance_to_reveal()?;
        for (seat, reveal) in reveals {
            self.steward.submit_seat_reveal_via_xrpld(seat, reveal)?;
        }

        if timed_out {
            for seat in 0..seat_count {
                if !submitted_seats.contains(&seat) && self.steward.seat_has_regent(seat) {
                    let _ = self.steward.exercise_regent_delegation_on_xrpld(seat)?;
                    self.regent_timeout_turns
                        .push(RegentTimeoutRecord { turn, seat });
                }
            }
        }

        let summary = self.steward.sweep_turn(expected_round, &drand_sig)?;
        if early_advance {
            self.early_advanced_turns.push(turn);
        }

        if summary.public_receipt.season_closed
            || self.steward.phase() == TurnPhase::AwaitingMandateReveal
        {
            let (report, log, eos) = self.steward.finalize_season_artifacts()?;
            let replay_bytes = SeasonReplayLog::to_json_pretty_bytes(&log)?;
            self.completed = Some((report, replay_bytes, eos));
        } else {
            self.turn_opened_at = Instant::now();
            let next_turn = self.steward.turn();
            let _ = self.whisper_coord.advance_window(next_turn, 1);
        }
        Ok(())
    }
}

/// Nonblocking loopback HTTP/1.1 server pumping a [`StewardTableCoordinator`] on `127.0.0.1:<port>`.
pub struct StewardLoopbackServer<'a, T: Transport, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    listener: TcpListener,
    base_url: String,
    coordinator: StewardTableCoordinator<'a, T, B>,
}

impl<'a, T: Transport, B> StewardLoopbackServer<'a, T, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    /// Binds a nonblocking loopback HTTP server on `127.0.0.1:<port>` (`0` selects an ephemeral port).
    pub fn bind_loopback(
        coordinator: StewardTableCoordinator<'a, T, B>,
        port: u16,
    ) -> Result<Self, StewardError> {
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
            StewardError::Protocol(format!(
                "failed to bind Steward loopback server on 127.0.0.1:{port}: {e}"
            ))
        })?;
        let local_addr = listener.local_addr().map_err(|e| {
            StewardError::Protocol(format!("failed reading bound loopback port: {e}"))
        })?;
        listener.set_nonblocking(true).map_err(|e| {
            StewardError::Protocol(format!("failed setting nonblocking listener: {e}"))
        })?;
        let base_url = format!("http://127.0.0.1:{}", local_addr.port());
        Ok(Self {
            listener,
            base_url,
            coordinator,
        })
    }

    /// Loopback URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Borrows the inner [`StewardTableCoordinator`].
    #[must_use]
    pub const fn coordinator(&self) -> &StewardTableCoordinator<'a, T, B> {
        &self.coordinator
    }

    /// Mutably borrows the inner [`StewardTableCoordinator`].
    pub fn coordinator_mut(&mut self) -> &mut StewardTableCoordinator<'a, T, B> {
        &mut self.coordinator
    }

    /// Advances turn timers and serves up to 16 queued HTTP connections without blocking.
    pub fn poll_once(&mut self) -> Result<bool, StewardError> {
        let mut did_work = self.coordinator.check_clock_and_maybe_advance()?;
        for _ in 0..16 {
            match self.listener.accept() {
                Ok((mut stream, _peer)) => {
                    did_work = true;
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    if let Ok(cloned) = stream.try_clone() {
                        let mut reader = BufReader::new(cloned);
                        handle_steward_http_conn(&mut reader, &mut stream, &mut self.coordinator);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    return Err(StewardError::Protocol(format!(
                        "loopback accept error: {err}"
                    )));
                }
            }
        }
        if self.coordinator.check_clock_and_maybe_advance()? {
            did_work = true;
        }
        Ok(did_work)
    }
}

fn handle_steward_http_conn<R: BufRead, W: Write, T: Transport, B>(
    reader: &mut R,
    writer: &mut W,
    coord: &mut StewardTableCoordinator<'_, T, B>,
) where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_length = 0usize;
    loop {
        let mut header_line = String::new();
        if reader.read_line(&mut header_line).is_err() {
            return;
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(len) = val.trim().parse::<usize>()
        {
            content_length = len.min(256 * 1024);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        write_http_bytes(
            writer,
            400,
            "application/json",
            b"{\"error\":\"truncated body\"}",
        );
        return;
    }

    let (status, content_type, resp_bytes): (u16, &str, Vec<u8>) = match (method, path) {
        ("GET", "/v1/table-info") => (
            200,
            "application/json",
            serde_json::to_vec(&coord.table_info()).unwrap_or_else(|_| b"{}".to_vec()),
        ),
        ("POST", "/v1/join") => match serde_json::from_slice::<SignedJoinRequest>(&body) {
            Ok(req) => match coord.handle_join(&req) {
                Ok(snap) => (
                    200,
                    "application/json",
                    serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                ),
                Err((code, msg)) => (
                    code,
                    "application/json",
                    serde_json::json!({ "error": msg }).to_string().into_bytes(),
                ),
            },
            Err(e) => (
                400,
                "application/json",
                serde_json::json!({ "error": format!("bad join json: {e}") })
                    .to_string()
                    .into_bytes(),
            ),
        },
        ("GET", p) if p.starts_with("/v1/state/") => {
            let seat_str = &p["/v1/state/".len()..];
            match seat_str.parse::<u8>() {
                Ok(seat) => {
                    let _ = coord.check_clock_and_maybe_advance();
                    match coord.snapshot_for_seat(seat) {
                        Ok(snap) => (
                            200,
                            "application/json",
                            serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                        ),
                        Err(e) => (
                            400,
                            "application/json",
                            serde_json::json!({ "error": e.to_string() })
                                .to_string()
                                .into_bytes(),
                        ),
                    }
                }
                Err(_) => (
                    400,
                    "application/json",
                    b"{\"error\":\"invalid seat\"}".to_vec(),
                ),
            }
        }
        ("POST", "/v1/market-action") => {
            match serde_json::from_slice::<SignedMarketActionRequest>(&body) {
                Ok(req) => match coord.handle_market_action(&req) {
                    Ok(snap) => (
                        200,
                        "application/json",
                        serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                    ),
                    Err((code, msg)) => (
                        code,
                        "application/json",
                        serde_json::json!({ "error": msg }).to_string().into_bytes(),
                    ),
                },
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::json!({ "error": format!("bad market action json: {e}") })
                        .to_string()
                        .into_bytes(),
                ),
            }
        }
        ("POST", "/v1/submit-turn") => {
            match serde_json::from_slice::<SignedTurnSubmissionRequest>(&body) {
                Ok(req) => match coord.handle_submit_turn(&req) {
                    Ok(snap) => (
                        200,
                        "application/json",
                        serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                    ),
                    Err((code, msg)) => (
                        code,
                        "application/json",
                        serde_json::json!({ "error": msg }).to_string().into_bytes(),
                    ),
                },
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::json!({ "error": format!("bad submit-turn json: {e}") })
                        .to_string()
                        .into_bytes(),
                ),
            }
        }
        ("POST", "/v1/whisper/submit") => {
            match serde_json::from_slice::<serde_json::Value>(&body) {
                Ok(raw) => match coord.handle_whisper_submit(&raw) {
                    Ok(()) => (200, "application/json", b"{\"accepted\":true}".to_vec()),
                    Err((code, msg)) => (
                        code,
                        "application/json",
                        serde_json::json!({ "error": msg }).to_string().into_bytes(),
                    ),
                },
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::json!({ "error": format!("bad whisper json: {e}") })
                        .to_string()
                        .into_bytes(),
                ),
            }
        }
        ("POST", "/v1/whisper/tick") => match coord.handle_whisper_tick() {
            Ok(rel) => (
                200,
                "application/json",
                serde_json::to_vec(&rel).unwrap_or_else(|_| b"{}".to_vec()),
            ),
            Err((code, msg)) => (
                code,
                "application/json",
                serde_json::json!({ "error": msg }).to_string().into_bytes(),
            ),
        },
        ("GET", "/v1/replay-bytes") => match coord.completed() {
            Some((_, bytes, _)) => (200, "application/json", bytes.clone()),
            None => (
                409,
                "application/json",
                b"{\"error\":\"season replay not ready until completion\"}".to_vec(),
            ),
        },
        ("GET", p) if p.starts_with("/v1/transcript-source/") => {
            let seat_str = &p["/v1/transcript-source/".len()..];
            match seat_str.parse::<u8>() {
                Ok(seat) if seat < coord.steward().seat_count() => (
                    200,
                    "application/json",
                    serde_json::to_vec(&coord.transcript_source_for_seat(seat))
                        .unwrap_or_else(|_| b"{}".to_vec()),
                ),
                _ => (
                    400,
                    "application/json",
                    b"{\"error\":\"invalid seat\"}".to_vec(),
                ),
            }
        }
        _ => (
            404,
            "application/json",
            b"{\"error\":\"not found\"}".to_vec(),
        ),
    };

    write_http_bytes(writer, status, content_type, &resp_bytes);
}

fn write_http_bytes<W: Write>(stream: &mut W, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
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
                clock_scale: 4_000, // 600s / 4000 = 150ms per turn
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

        // Turn 2: seats 0, 2, 3 submit; seat 1 times out -> scaled LiveClub clock invokes RegentDoctrine!
        let mut t2_handles = Vec::new();
        for s in [0_u8, 2_u8, 3_u8] {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            t2_handles.push(std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.submit_turn_bundle(&mut k, TableId(9701), 2, s, SealedOrderBundle::default())
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while srv.coordinator().steward().turn() == 2 && Instant::now() < deadline {
            must(srv.poll_once(), "poll t2 timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        for h in t2_handles {
            let res = h.join().unwrap_or_else(|_| panic!("t2 thread panicked"));
            must(res, "submit t2");
        }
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
            let dl = Instant::now() + Duration::from_secs(5);
            while srv.coordinator().steward().turn() == turn_num && Instant::now() < dl {
                must(srv.poll_once(), "poll timeout conversion");
                std::thread::sleep(Duration::from_millis(10));
            }
            for h in ths {
                let res = h.join().unwrap_or_else(|_| panic!("turn thread panicked"));
                must(res, "submit turn");
            }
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

        // Exercise HTTP handler routes directly over in-memory buffers
        let call_http = |c: &mut StewardTableCoordinator<'_, _, _>, req_bytes: &[u8]| -> String {
            let mut reader = BufReader::new(std::io::Cursor::new(req_bytes));
            let mut writer = Vec::new();
            handle_steward_http_conn(&mut reader, &mut writer, c);
            String::from_utf8_lossy(&writer).into_owned()
        };

        assert!(call_http(&mut coord, b"").is_empty());
        assert!(
            call_http(
                &mut coord,
                b"POST /v1/join HTTP/1.1\r\nContent-Length: 50\r\n\r\nshort"
            )
            .starts_with("HTTP/1.1 400 Bad Request")
        );
        for (route, code) in [
            ("GET /v1/table-info HTTP/1.1\r\n\r\n", "HTTP/1.1 200 OK"),
            (
                "POST /v1/join HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
                "HTTP/1.1 400 Bad Request",
            ),
            (
                "GET /v1/state/bad HTTP/1.1\r\n\r\n",
                "HTTP/1.1 400 Bad Request",
            ),
            (
                "GET /v1/state/9 HTTP/1.1\r\n\r\n",
                "HTTP/1.1 400 Bad Request",
            ),
            (
                "POST /v1/market-action HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
                "HTTP/1.1 400 Bad Request",
            ),
            (
                "POST /v1/submit-turn HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
                "HTTP/1.1 400 Bad Request",
            ),
            (
                "POST /v1/whisper/submit HTTP/1.1\r\nContent-Length: 4\r\n\r\nnull",
                "HTTP/1.1 422 Unprocessable Entity",
            ),
            (
                "GET /v1/replay-bytes HTTP/1.1\r\n\r\n",
                "HTTP/1.1 409 Conflict",
            ),
            (
                "GET /v1/transcript-source/0 HTTP/1.1\r\n\r\n",
                "HTTP/1.1 200 OK",
            ),
            (
                "GET /v1/transcript-source/9 HTTP/1.1\r\n\r\n",
                "HTTP/1.1 400 Bad Request",
            ),
            ("GET /v1/nope HTTP/1.1\r\n\r\n", "HTTP/1.1 404 Not Found"),
            ("POST /v1/whisper/tick HTTP/1.1\r\n\r\n", "HTTP/1.1 200 OK"),
            (
                "POST /v1/whisper/submit HTTP/1.1\r\nContent-Length: 1\r\n\r\n{",
                "HTTP/1.1 400 Bad Request",
            ),
        ] {
            let resp = call_http(&mut coord, route.as_bytes());
            assert!(resp.starts_with(code), "route `{route}` gave `{resp}`");
        }
        let m_json = must(serde_json::to_string(&bad_msig), "m_json");
        let t_json = must(serde_json::to_string(&bad_tsig), "t_json");
        assert!(
            call_http(
                &mut coord,
                format!(
                    "POST /v1/market-action HTTP/1.1\r\nContent-Length: {}\r\n\r\n{m_json}",
                    m_json.len()
                )
                .as_bytes(),
            )
            .starts_with("HTTP/1.1 401 Unauthorized")
        );
        assert!(
            call_http(
                &mut coord,
                format!(
                    "POST /v1/submit-turn HTTP/1.1\r\nContent-Length: {}\r\n\r\n{t_json}",
                    t_json.len()
                )
                .as_bytes(),
            )
            .starts_with("HTTP/1.1 401 Unauthorized")
        );
        let m2_json = must(
            serde_json::to_string(&sign_market(&mut k0, TableId(9703), 1, 0, 2, &action0)),
            "m2_json",
        );
        assert!(
            call_http(
                &mut coord,
                format!(
                    "POST /v1/market-action HTTP/1.1\r\nContent-Length: {}\r\n\r\n{m2_json}",
                    m2_json.len()
                )
                .as_bytes(),
            )
            .starts_with("HTTP/1.1 200 OK")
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

        let release = must(
            coord
                .handle_whisper_tick()
                .map_err(|(c, m)| format!("{c}: {m}")),
            "release whisper",
        );
        assert_eq!(release.accepted_count, 1);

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
}
