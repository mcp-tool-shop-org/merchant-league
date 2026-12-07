//! `GameTableSteward`: bridges `TurnEngine` (`TableMode::Game`) onto public XRPL Testnet and
//! stand-alone `xrpld` over [`crate::StewardLedgerClient`] (`docs/game-mode-protocol.md` §§1–3).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;

use league_core::{
    AssetId, CommitmentHash, CreditTier, DRAND_QUICKNET_GENESIS_UNIX, DRAND_QUICKNET_PERIOD_SECS,
    DrandBeaconAuthStatus, DrandLedgerAnchorProof, DrandSchedule, EngineError, FinalScoreboard,
    LoggedTurn, MandateReveal, MarketAction, OrderReveal, PublicSweepReceipt, PublicTableSpec,
    ReplayOutcome, SealedMandateDeal, SeasonReplayLog, Seat, SeatIdentity, TableId, TableMode,
    TableSpec, Turn, TurnEngine, TurnPhase, Units, compute_mandate_commitment,
    compute_season_metrics, derive_drand_beacon, eval_vrf_alpha, replay_season,
    replay_season_with_state_predicates,
};
use league_ledger::client::LedgerError;
use league_season::{WipeProbeInput, WipeSignal, detect_ledger_wipe, ledger_went_backwards};
use league_seat_types::{
    EndOfSeasonData, RemoteSeatObservationEnvelope, ReplayExportState, TranscriptExportState,
};
use league_standalone::client::{StandAloneAccount, StandAloneError};
use league_standalone::conformance::PREIMAGE_32_FINISH_FEE_DROPS;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::amount::{asset_currency_code, format_milli_units, parse_iou_milli_exact};
use crate::archivist::{
    ArchivistEvent, ArchivistMirror, MaterializedArchivistState, MirroredCharter,
    MirroredCommitEscrow, MirroredNativeCheck, MirroredNativeEscrow,
};
use crate::codec::{
    REGENT_DELEGATE_PERMISSIONS, TF_SET_AUTH, TF_SET_NO_RIPPLE, TicketPool, clawback_iou_json,
    configure_steward_authority, delete_credential, issue_and_accept_credential,
    open_authorized_trust_line, payment_iou_json, publish_oracle_prices, reply_transaction_result,
    set_permissioned_domain, split_batch_chunks, submit_check_cancel, submit_check_cash,
    submit_check_create_with_hash, submit_delegate_set, submit_escrow_cancel, submit_escrow_create,
    submit_escrow_finish, submit_escrow_finish_with_hash, submit_single_clawback,
    submit_single_payment,
};
use crate::error::StewardError;
use crate::firewall::{MemoFirewall, VerifiedCommitIngress, encode_commit_memos_json};
use crate::ledger_client::{StewardAccountRole, StewardLedgerClient, WaveBatchItem, WaveTxItem};
use crate::phoenix::{PhoenixRehydrationOutcome, execute_three_wave_phoenix};
use crate::reserve::{
    DEFAULT_TESTNET_FAUCET_GRANT_DROPS, ReserveParams, StewardReservePool, estimate_table_reserves,
};

const DEFAULT_TRUST_LINE_LIMIT: &str = "1000000";
const INITIAL_TICKET_COUNT: u32 = 40;
const TESTNET_BOOTSTRAP_STEWARD_TICKETS: u32 = 80;
const TICKET_REPLENISH_THRESHOLD: usize = 6;
const DEFAULT_TURN_SPAN_RIPPLE_SECS: u64 = 400;

/// Maximum total Phase-1 [`MarketAction`] submissions (accepted or rejected) admitted per seat per turn.
pub const MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN: usize = 64;

/// Validated `xrpld` ledger-time window for one active `TableMode::Game` turn (`docs/game-mode-protocol.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardTurnWindow {
    /// Turn number (`1..=32`).
    pub turn: u8,
    /// Validated `xrpld` Ripple-epoch `close_time` when this turn opened.
    pub open_ripple_close: u64,
    /// Validated `xrpld` Ripple-epoch `close_time` at which `cancel_lock` engages.
    pub lock_ripple_close: u64,
    /// Validated `xrpld` Ripple-epoch `close_time` at which Phase-2 commits expire.
    pub commit_close_ripple: u64,
    /// Logical Unix timestamp at which `cancel_lock` engages.
    pub lock_unix: u64,
    /// Logical Unix commit cutoff (`< T_beacon(turn)` by at least `3s`, `#51`).
    pub commit_close_unix: u64,
    /// Scheduled `drand quicknet` beacon publication timestamp `t_round(expected_round)`.
    pub beacon_unix: u64,
    /// Pre-named `drand quicknet` round for this turn.
    pub expected_drand_round: u64,
}

/// Telemetry emitted after one Phase-3 Sweep + `BatchV1_1` ledger reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnSettlementSummary {
    /// Completed turn number (`1..=32`).
    pub turn: u8,
    /// Public sweep receipt (scrubbed of private raw-engine fields).
    pub public_receipt: PublicSweepReceipt,
    /// Count of `BatchV1_1` (`tfAllOrNothing`) outer envelopes submitted during Sweep.
    pub batch_count: usize,
    /// Outer `Batch` transaction hashes verified on `xrpld`.
    pub batch_hashes: Vec<String>,
    /// Total inner legs verified (`ParentBatchID` + `tesSUCCESS`).
    pub batch_inner_legs_verified: usize,
    /// `OracleSet` transaction hashes published this turn.
    pub oracle_tx_hashes: Vec<String>,
    /// Count of Phase-1 actions rejected during this turn (including `CancelLocked`).
    pub rejected_market_actions: usize,
    /// Whether `cancel_lock` engaged on this turn via validated `close_time`.
    pub cancel_lock_engaged: bool,
    /// Validated `xrpld` ledger index after post-sweep `account_lines` parity passed.
    pub settled_ledger_index: u64,
}

/// Terminal settlement and offline replay verification proof for a completed season.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeasonSettlementReport {
    /// Table identifier.
    pub table_id: u64,
    /// Seat count (`4..=6`).
    pub seat_count: u8,
    /// Terminal turn (`24..=32`).
    pub closed_turn: u8,
    /// Verified `AccountRoot.Flags` bitmask on Authority (`RequireAuth|Clawback|Locking|DefaultRipple|DisallowXRP`).
    pub authority_flags: u32,
    /// Table `PermissionedDomain` ID on `xrpld`.
    pub table_domain_id: String,
    /// Total `BatchV1_1` outer batches verified across the season.
    pub total_batches_verified: usize,
    /// Total inner batch legs verified across the season.
    pub total_inner_legs_verified: usize,
    /// Total `MemoData` firewall drops recorded across the season.
    pub total_firewall_drops: usize,
    /// Total post-lock `CancelOffer` refusals recorded across the season.
    pub total_post_lock_cancel_refusals: usize,
    /// Live `FinalScoreboard` computed from `TurnEngine::finalize_season`.
    pub scoreboard: FinalScoreboard,
    /// Offline `replay_season` authentication status (`Authenticated`).
    pub drand_auth_status: DrandBeaconAuthStatus,
    /// Offline `replay_season` scoreboard (guaranteed equal to `scoreboard` with `0` divergence).
    pub replay_scoreboard: FinalScoreboard,
}

/// Redacting XRPL signing keyring for Steward, seats, and Standing Regents.
pub struct StewardKeyRing {
    /// Table Authority/Steward signing account.
    pub steward_account: StandAloneAccount,
    /// Seated player signing accounts (`0..seat_count`).
    pub seat_accounts: Vec<StandAloneAccount>,
    /// Optional Standing Regent delegate signing accounts (`0..seat_count`).
    pub regent_accounts: Vec<Option<StandAloneAccount>>,
}

impl fmt::Debug for StewardKeyRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seat_addrs: Vec<&str> = self
            .seat_accounts
            .iter()
            .map(StandAloneAccount::address)
            .collect();
        f.debug_struct("StewardKeyRing")
            .field("steward_address", &self.steward_account.address())
            .field("seat_addresses", &seat_addrs)
            .field("keys", &"<redacted>")
            .finish()
    }
}

impl StewardKeyRing {
    /// Clone this keyring via validated `ed25519` seed reconstruction.
    pub fn try_clone(&self) -> Result<Self, StewardError> {
        let steward_account = self.steward_account.clone_ed25519()?;
        let mut seat_accounts = Vec::with_capacity(self.seat_accounts.len());
        for acc in &self.seat_accounts {
            seat_accounts.push(acc.clone_ed25519()?);
        }
        let mut regent_accounts = Vec::with_capacity(self.regent_accounts.len());
        for reg in &self.regent_accounts {
            regent_accounts.push(match reg {
                Some(acc) => Some(acc.clone_ed25519()?),
                None => None,
            });
        }
        Ok(Self {
            steward_account,
            seat_accounts,
            regent_accounts,
        })
    }
}

/// Client-detached Steward snapshot holding only the signing keyring, reserve pool, and
/// event-sourced [`ArchivistMirror`] across node restarts or container kills.
#[derive(Debug)]
pub struct DisconnectedSteward {
    keyring: StewardKeyRing,
    archivist: ArchivistMirror,
    reserve_pool: StewardReservePool,
    last_observed_ledger: u64,
    last_genesis_hash: Option<String>,
}

impl DisconnectedSteward {
    /// Borrow the event-sourced [`ArchivistMirror`].
    #[must_use]
    pub fn archivist(&self) -> &ArchivistMirror {
        &self.archivist
    }

    /// Borrow the mutable [`ArchivistMirror`] (for serialization round-trip replacement tests).
    pub fn archivist_mut(&mut self) -> &mut ArchivistMirror {
        &mut self.archivist
    }

    /// Borrow the Steward reserve pool ledger.
    #[must_use]
    pub fn reserve_pool(&self) -> &StewardReservePool {
        &self.reserve_pool
    }

    /// Highest validated ledger index observed prior to disconnect.
    #[must_use]
    pub const fn last_observed_ledger(&self) -> u64 {
        self.last_observed_ledger
    }

    /// Consume into `(keyring, archivist, reserve_pool, last_observed_ledger, last_genesis_hash)`.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        StewardKeyRing,
        ArchivistMirror,
        StewardReservePool,
        u64,
        Option<String>,
    ) {
        (
            self.keyring,
            self.archivist,
            self.reserve_pool,
            self.last_observed_ledger,
            self.last_genesis_hash,
        )
    }

    /// Materialize a live [`GameTableSteward`] bound to `client` strictly from `self.archivist`.
    pub fn reconnect<'b, C: StewardLedgerClient>(
        self,
        client: &'b C,
    ) -> Result<GameTableSteward<'b, C>, StewardError> {
        GameTableSteward::from_archivist_mirror(
            client,
            self.archivist,
            self.keyring,
            self.reserve_pool,
            self.last_observed_ledger,
            self.last_genesis_hash,
        )
    }
}

/// Summary returned by [`GameTableSteward::rehydrate_if_wiped`] after 3-wave Phoenix recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoenixRehydrationReport {
    /// Wipe signal code (`WIPE_AUTHORITY_MISSING`, `WIPE_LEDGER_REWIND`, `WIPE_GENESIS_CHANGED`).
    pub wipe_code: String,
    /// Full 3-wave Phoenix execution metrics and remapped object IDs.
    pub phoenix: PhoenixRehydrationOutcome,
    /// Updated turn window anchored on the fresh ledger's `close_time`.
    pub active_window: StewardTurnWindow,
    /// Active turn (`1..=32`) at recovery.
    pub turn: u8,
}

#[derive(Debug, Clone)]
struct NativeEscrowRecord {
    owner_seat: u8,
    dest_seat: u8,
    xrpl_sequence: u32,
    condition_hex: String,
    finish_after_ripple: Option<u64>,
    cancel_after_ripple: u64,
    create_tx_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct NativeCheckRecord {
    drawer_seat: u8,
    payee_seat: u8,
    amount_milli: Units,
    check_id: String,
    create_tx_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct CommitEscrowRecord {
    sequence: u32,
    condition_hex: String,
    fulfillment_hex: String,
    create_tx_hash: Option<String>,
}

/// Stateful Phase-1 Game Mode Steward bridging `TurnEngine` onto any checked
/// [`StewardLedgerClient`] (`StandAlone` `xrpld` or live public XRPL `TestnetLedgerClient`).
pub struct GameTableSteward<'a, C: StewardLedgerClient> {
    client: &'a C,
    engine: TurnEngine,
    layout_seed: u64,
    sealed_deal: SealedMandateDeal,
    mandate_commits: Vec<Option<CommitmentHash>>,
    mandate_reveals: Vec<Option<MandateReveal>>,
    steward_account: StandAloneAccount,
    seat_accounts: Vec<StandAloneAccount>,
    regent_accounts: Vec<Option<StandAloneAccount>>,
    steward_tickets: TicketPool,
    seat_tickets: Vec<TicketPool>,
    cred_currency: String,
    raw_currencies: Vec<String>,
    refined_currencies: Vec<String>,
    authority_flags: u32,
    table_domain_id: String,
    cartel_domain_ids: BTreeMap<u8, String>,
    cartel_member_credentials: BTreeMap<u8, BTreeSet<u8>>,
    last_credit_tiers: Vec<CreditTier>,
    last_identities: Vec<SeatIdentity>,
    last_charter_holders: BTreeMap<league_core::CharterRole, u8>,
    last_observed_ledger: u64,
    last_genesis_hash: Option<String>,
    last_oracle_update_time: u32,
    turn_span_ripple_secs: u64,
    window: StewardTurnWindow,
    firewall: MemoFirewall,
    native_escrows: BTreeMap<u64, NativeEscrowRecord>,
    custody_escrows: BTreeSet<u64>,
    native_checks: BTreeMap<u64, NativeCheckRecord>,
    active_commit_escrows: BTreeMap<u8, CommitEscrowRecord>,
    turn_market_actions: Vec<MarketAction>,
    turn_cancel_lock_at: Option<u32>,
    turn_rejected_count: usize,
    turn_commitments: BTreeMap<u8, CommitmentHash>,
    turn_reveals: BTreeMap<u8, OrderReveal>,
    logged_turns: Vec<LoggedTurn>,
    live_state_digests: Vec<[u8; 32]>,
    archivist: ArchivistMirror,
    reserve_pool: StewardReservePool,
    total_batches_verified: usize,
    total_inner_legs_verified: usize,
    total_post_lock_cancel_refusals: usize,
}

impl<'a, C: StewardLedgerClient> GameTableSteward<'a, C> {
    /// Bootstrap a complete `TableMode::Game` table on `client` from `spec`, `layout_seed`, and
    /// `sealed_deal`: configures Authority flags, opens authorized `CRED` + `2N` commodity trust
    /// lines, allocates `TicketCreate` pools, issues `Credentials` + `PermissionedDomainSet`,
    /// sets up `DelegateSet` Standing Regents, mints starting `CRED`, and checks `0` milli-unit
    /// initial `account_lines` parity.
    pub fn bootstrap(
        client: &'a C,
        spec: TableSpec,
        layout_seed: u64,
        sealed_deal: SealedMandateDeal,
    ) -> Result<Self, StewardError> {
        Self::bootstrap_with_ripple_turn_span(
            client,
            spec,
            layout_seed,
            sealed_deal,
            DEFAULT_TURN_SPAN_RIPPLE_SECS,
        )
    }

    /// Variant of [`Self::bootstrap`] accepting an explicit [`StewardKeyRing`] (for recycled
    /// between-season accounts or multi-process crash-recovery drills) with the default turn span.
    pub fn bootstrap_with_keyring(
        client: &'a C,
        spec: TableSpec,
        layout_seed: u64,
        sealed_deal: SealedMandateDeal,
        keyring: StewardKeyRing,
    ) -> Result<Self, StewardError> {
        Self::bootstrap_with_ripple_turn_span_and_keyring(
            client,
            spec,
            layout_seed,
            sealed_deal,
            DEFAULT_TURN_SPAN_RIPPLE_SECS,
            Some(keyring),
        )
    }

    /// Variant of [`Self::bootstrap`] accepting an explicit per-turn `xrpld` `close_time` span
    /// (in Ripple seconds) for deterministic window testing.
    pub fn bootstrap_with_ripple_turn_span(
        client: &'a C,
        spec: TableSpec,
        layout_seed: u64,
        sealed_deal: SealedMandateDeal,
        turn_span_ripple_secs: u64,
    ) -> Result<Self, StewardError> {
        Self::bootstrap_with_ripple_turn_span_and_keyring(
            client,
            spec,
            layout_seed,
            sealed_deal,
            turn_span_ripple_secs,
            None,
        )
    }

    /// Variant of [`Self::bootstrap_with_keyring`] accepting an explicit per-turn `xrpld`
    /// `close_time` span (`turn_span_ripple_secs`) and optional pre-funded [`StewardKeyRing`].
    pub fn bootstrap_with_ripple_turn_span_and_keyring(
        client: &'a C,
        spec: TableSpec,
        layout_seed: u64,
        sealed_deal: SealedMandateDeal,
        turn_span_ripple_secs: u64,
        explicit_keyring: Option<StewardKeyRing>,
    ) -> Result<Self, StewardError> {
        if spec.mode != TableMode::Game {
            return Err(StewardError::Protocol(format!(
                "GameTableSteward requires TableMode::Game, got {:?}",
                spec.mode
            )));
        }
        if turn_span_ripple_secs < 20 {
            return Err(StewardError::Protocol(format!(
                "turn_span_ripple_secs must be >= 20, got {turn_span_ripple_secs}"
            )));
        }
        let schedule = spec.drand_schedule.ok_or_else(|| {
            StewardError::Protocol("TableMode::Game TableSpec requires drand_schedule".into())
        })?;
        schedule.validate()?;

        let _amendments = client.verify_boot_amendments()?;
        let mut engine = TurnEngine::new(spec.clone())?;
        let n = usize::from(spec.seat_count);

        if let Some(ref kr) = explicit_keyring {
            if kr.seat_accounts.len() != n || kr.regent_accounts.len() != n {
                return Err(StewardError::Protocol(format!(
                    "explicit keyring length mismatch: seats={}, regents={}, expected {n}",
                    kr.seat_accounts.len(),
                    kr.regent_accounts.len()
                )));
            }
            for (s_idx, seat_cfg) in spec.seats.iter().enumerate() {
                if seat_cfg.regent.is_some() != kr.regent_accounts[s_idx].is_some() {
                    return Err(StewardError::Protocol(format!(
                        "explicit keyring regent presence mismatch for seat {s_idx}"
                    )));
                }
            }
        }

        let cred_currency = asset_currency_code(AssetId::Cred)?;
        let mut raw_currencies = Vec::with_capacity(n);
        let mut refined_currencies = Vec::with_capacity(n);
        for i in 0..spec.seat_count {
            raw_currencies.push(asset_currency_code(AssetId::Raw(i))?);
            refined_currencies.push(asset_currency_code(AssetId::Refined(i))?);
        }

        let steward_drops = client.bootstrap_funding_drops(StewardAccountRole::Steward);
        let seat_drops = client.bootstrap_funding_drops(StewardAccountRole::Seat);
        let regent_drops = client.bootstrap_funding_drops(StewardAccountRole::Regent);

        let (
            steward_account,
            authority_flags,
            mut steward_tickets,
            seat_accounts,
            regent_accounts,
            seat_tickets,
            seat_addresses,
            last_credit_tiers,
            last_identities,
            table_domain_id,
            mut total_batches_verified,
            mut total_inner_legs_verified,
        ) = if client.is_standalone() {
            let (steward_account, mut pre_seats, mut pre_regents) = match explicit_keyring {
                Some(kr) => {
                    let _ = client
                        .fund_existing_account(kr.steward_account.address(), steward_drops)?;
                    (
                        kr.steward_account,
                        Some(kr.seat_accounts.into_iter()),
                        Some(kr.regent_accounts.into_iter()),
                    )
                }
                None => {
                    let (acc, _) = client.fund_new_account(steward_drops)?;
                    (acc, None, None)
                }
            };
            let authority_flags = configure_steward_authority(client, &steward_account)?;

            let mut steward_tickets = TicketPool::default();
            steward_tickets.allocate(client, &steward_account, INITIAL_TICKET_COUNT)?;

            let mut seat_accounts = Vec::with_capacity(n);
            let mut regent_accounts = Vec::with_capacity(n);
            let mut seat_tickets = Vec::with_capacity(n);
            let mut seat_addresses = Vec::with_capacity(n);

            for seat_cfg in &spec.seats {
                let seat_acc = if let Some(ref mut it) = pre_seats {
                    let acc = it.next().ok_or_else(|| {
                        StewardError::Protocol("missing explicit seat account".into())
                    })?;
                    let _ = client.fund_existing_account(acc.address(), seat_drops)?;
                    acc
                } else {
                    client.fund_new_account(seat_drops)?.0
                };
                let mut pool = TicketPool::default();
                pool.allocate(client, &seat_acc, INITIAL_TICKET_COUNT)?;

                let regent_opt = if seat_cfg.regent.is_some() {
                    let regent_acc = if let Some(ref mut it) = pre_regents {
                        let acc = it.next().flatten().ok_or_else(|| {
                            StewardError::Protocol("missing explicit regent account".into())
                        })?;
                        let _ = client.fund_existing_account(acc.address(), regent_drops)?;
                        acc
                    } else {
                        client.fund_new_account(regent_drops)?.0
                    };
                    let reply = submit_delegate_set(
                        client,
                        &seat_acc,
                        &regent_acc,
                        REGENT_DELEGATE_PERMISSIONS,
                    )?;
                    let validated = reply
                        .get("validated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let result = reply
                        .get("meta")
                        .and_then(|m| m.get("TransactionResult"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    if !validated || result != "tesSUCCESS" {
                        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                            tx_type: "DelegateSet".to_string(),
                            result: result.to_string(),
                        }));
                    }
                    Some(regent_acc)
                } else {
                    if let Some(ref mut it) = pre_regents {
                        let _ = it.next();
                    }
                    None
                };

                seat_addresses.push(seat_acc.address().to_string());
                seat_accounts.push(seat_acc);
                regent_accounts.push(regent_opt);
                seat_tickets.push(pool);
            }

            // Issue and accept seat identity + CREDIT_AAA credentials, then bind table PermissionedDomain.
            let mut last_credit_tiers = Vec::with_capacity(n);
            let mut last_identities = Vec::with_capacity(n);
            for (idx, seat_acc) in seat_accounts.iter().enumerate() {
                let identity = spec.seats[idx].identity;
                let id_cred = seat_identity_credential(identity);
                issue_and_accept_credential(
                    client,
                    &steward_account,
                    seat_acc,
                    id_cred,
                    None,
                    None,
                )?;
                issue_and_accept_credential(
                    client,
                    &steward_account,
                    seat_acc,
                    credit_tier_credential(CreditTier::Aaa),
                    None,
                    None,
                )?;
                last_credit_tiers.push(CreditTier::Aaa);
                last_identities.push(identity);
            }

            let table_domain_id = set_permissioned_domain(
                client,
                &steward_account,
                None,
                &["SEAT_HUMAN", "SEAT_AI_SYNDICATE"],
            )?;

            // Open and authorize trust lines for CRED and all 2N commodities across every seat.
            for (s_idx, seat_acc) in seat_accounts.iter().enumerate() {
                let mut all_currencies = Vec::with_capacity(1 + 2 * n);
                all_currencies.push(cred_currency.as_str());
                for c in &raw_currencies {
                    all_currencies.push(c.as_str());
                }
                for c in &refined_currencies {
                    all_currencies.push(c.as_str());
                }
                for currency in all_currencies {
                    steward_tickets.ensure_headroom(
                        client,
                        &steward_account,
                        TICKET_REPLENISH_THRESHOLD,
                        INITIAL_TICKET_COUNT,
                    )?;
                    seat_tickets[s_idx].ensure_headroom(
                        client,
                        seat_acc,
                        TICKET_REPLENISH_THRESHOLD,
                        INITIAL_TICKET_COUNT,
                    )?;
                    let st_t = steward_tickets.pop();
                    let se_t = seat_tickets[s_idx].pop();
                    open_authorized_trust_line(
                        client,
                        &steward_account,
                        seat_acc,
                        currency,
                        DEFAULT_TRUST_LINE_LIMIT,
                        st_t,
                        se_t,
                    )?;
                }
            }
            (
                steward_account,
                authority_flags,
                steward_tickets,
                seat_accounts,
                regent_accounts,
                seat_tickets,
                seat_addresses,
                last_credit_tiers,
                last_identities,
                table_domain_id,
                0_usize,
                0_usize,
            )
        } else {
            bootstrap_table_accounts_testnet_waves(
                client,
                &spec,
                explicit_keyring,
                steward_drops,
                seat_drops,
                regent_drops,
                &cred_currency,
                &raw_currencies,
                &refined_currencies,
            )?
        };

        // Mint starting CRED balances across all seats atomically via BatchV1_1.
        let mut mint_legs = Vec::new();
        let mut mint_targets = Vec::new();
        for (s_idx, seat_acc) in seat_accounts.iter().enumerate() {
            let init_cred = spec.seats[s_idx].initial_cred;
            if init_cred > 0 {
                mint_legs.push(payment_iou_json(
                    steward_account.address(),
                    seat_acc.address(),
                    steward_account.address(),
                    &cred_currency,
                    init_cred,
                )?);
                mint_targets.push((s_idx, init_cred));
            }
        }
        if mint_targets.len() == 1 {
            let (s_idx, init_cred) = mint_targets[0];
            let t = steward_tickets.pop();
            submit_single_payment(
                client,
                &steward_account,
                seat_accounts[s_idx].address(),
                steward_account.address(),
                &cred_currency,
                init_cred,
                t,
            )?;
        } else if mint_legs.len() >= 2 {
            for chunk in split_batch_chunks(&mint_legs) {
                let res = if client.is_standalone() {
                    client.submit_batch_all_or_nothing(
                        &steward_account,
                        chunk,
                        &[],
                        None,
                        None,
                        None,
                    )?
                } else {
                    steward_tickets.ensure_headroom(
                        client,
                        &steward_account,
                        chunk.len().saturating_add(2),
                        INITIAL_TICKET_COUNT,
                    )?;
                    client.submit_batch_all_or_nothing(
                        &steward_account,
                        chunk,
                        &[],
                        None,
                        Some(&mut steward_tickets),
                        None,
                    )?
                };
                total_batches_verified += 1;
                total_inner_legs_verified += res.inners.len();
            }
        }

        // Submit Turn-1 dealt mandate commitments into TurnEngine.
        let mut mandate_commits = Vec::with_capacity(n);
        let mut mandate_reveals = Vec::with_capacity(n);
        for (s_idx, seat_reveal) in sealed_deal.seat_reveals.iter().enumerate().take(n) {
            let commit = compute_mandate_commitment(spec.table_id, Seat(s_idx as u8), seat_reveal)?;
            engine.submit_mandate_commitment(Seat(s_idx as u8), commit)?;
            mandate_commits.push(Some(commit));
            mandate_reveals.push(Some(seat_reveal.clone()));
        }

        let (last_observed_ledger, open_ripple_close) = client.validated_close_time()?;
        let window = build_turn_window(
            1,
            open_ripple_close,
            turn_span_ripple_secs,
            spec.cancel_lock_bps,
            schedule,
        )?;
        let firewall = MemoFirewall::new(steward_account.address().to_string(), &seat_addresses);

        let regent_count = u8::try_from(regent_accounts.iter().filter(|r| r.is_some()).count())
            .map_err(|_| StewardError::Protocol("regent count overflow".into()))?;
        let reserve_params = ReserveParams::default();
        let mut reserve_pool =
            StewardReservePool::new(reserve_params, DEFAULT_TESTNET_FAUCET_GRANT_DROPS * 2);
        let reserve_est = estimate_table_reserves(
            &reserve_params,
            spec.seat_count,
            regent_count,
            INITIAL_TICKET_COUNT,
            24,
        )?;
        reserve_pool.allocate_table(reserve_est.total_table_estimate_drops)?;

        let regent_addresses: Vec<Option<String>> = regent_accounts
            .iter()
            .map(|opt| opt.as_ref().map(|a| a.address().to_string()))
            .collect();
        let initial_state_digest = engine.state_digest()?;
        let mut archivist = ArchivistMirror::new();
        archivist.append(ArchivistEvent::TableBootstrapped {
            table_id: spec.table_id.0,
            spec: Box::new(spec),
            layout_seed,
            sealed_deal: sealed_deal.clone(),
            mandate_commits: mandate_commits.clone(),
            mandate_reveals: mandate_reveals.clone(),
            turn_span_ripple_secs,
            steward_address: steward_account.address().to_string(),
            seat_addresses,
            regent_addresses,
            authority_flags,
            table_domain_id: table_domain_id.clone(),
            initial_ledger_index: last_observed_ledger,
            initial_window: window,
            initial_state_digest,
            bootstrap_batches_verified: total_batches_verified,
            bootstrap_inner_legs_verified: total_inner_legs_verified,
        })?;

        let steward = Self {
            client,
            engine,
            layout_seed,
            sealed_deal,
            mandate_commits,
            mandate_reveals,
            steward_account,
            seat_accounts,
            regent_accounts,
            steward_tickets,
            seat_tickets,
            cred_currency,
            raw_currencies,
            refined_currencies,
            authority_flags,
            table_domain_id,
            cartel_domain_ids: BTreeMap::new(),
            cartel_member_credentials: BTreeMap::new(),
            last_credit_tiers,
            last_identities,
            last_charter_holders: BTreeMap::new(),
            last_observed_ledger,
            last_genesis_hash: None,
            last_oracle_update_time: 0,
            turn_span_ripple_secs,
            window,
            firewall,
            native_escrows: BTreeMap::new(),
            custody_escrows: BTreeSet::new(),
            native_checks: BTreeMap::new(),
            active_commit_escrows: BTreeMap::new(),
            turn_market_actions: Vec::new(),
            turn_cancel_lock_at: None,
            turn_rejected_count: 0,
            turn_commitments: BTreeMap::new(),
            turn_reveals: BTreeMap::new(),
            logged_turns: Vec::new(),
            live_state_digests: Vec::new(),
            archivist,
            reserve_pool,
            total_batches_verified,
            total_inner_legs_verified,
            total_post_lock_cancel_refusals: 0,
        };
        steward.assert_account_lines_parity()?;
        Ok(steward)
    }

    /// Borrow the event-sourced [`ArchivistMirror`].
    #[must_use]
    pub fn archivist(&self) -> &ArchivistMirror {
        &self.archivist
    }

    /// Count of Phase-1 [`MarketAction`] submissions (accepted or rejected) recorded for `seat`
    /// during the currently active turn.
    #[must_use]
    pub fn turn_market_action_count_for_seat(&self, seat: u8) -> usize {
        self.turn_market_actions
            .iter()
            .filter(|act| action_actor_seat(act) == seat)
            .count()
    }

    fn refresh_seat_ticket_pool_or_invalidate(&mut self, s_idx: usize) {
        if let Some(acc) = self.seat_accounts.get(s_idx)
            && let Some(pool) = self.seat_tickets.get_mut(s_idx)
            && pool
                .refresh_from_ledger(self.client, acc.address())
                .is_err()
        {
            pool.invalidate();
        }
    }

    fn refresh_steward_ticket_pool_or_invalidate(&mut self) {
        if self
            .steward_tickets
            .refresh_from_ledger(self.client, self.steward_account.address())
            .is_err()
        {
            self.steward_tickets.invalidate();
        }
    }

    fn ensure_seat_wave_ticket_headroom(
        &mut self,
        seat_indices: &[usize],
    ) -> Result<(), StewardError> {
        let mut unique_indices = BTreeSet::new();
        let mut replenish_indices = Vec::new();
        for &s_idx in seat_indices {
            if !unique_indices.insert(s_idx) {
                continue;
            }
            if self.seat_tickets[s_idx].is_dirty()
                && let Err(err) = self.seat_tickets[s_idx]
                    .refresh_from_ledger(self.client, self.seat_accounts[s_idx].address())
            {
                self.seat_tickets[s_idx].invalidate();
                return Err(err);
            }
            if self.seat_tickets[s_idx].remaining() < TICKET_REPLENISH_THRESHOLD {
                replenish_indices.push(s_idx);
            }
        }
        if replenish_indices.is_empty() {
            return Ok(());
        }
        let ticket_items: Vec<WaveTxItem<'_>> = replenish_indices
            .iter()
            .map(|&s_idx| WaveTxItem {
                signer: &self.seat_accounts[s_idx],
                tx_json: json!({
                    "TransactionType": "TicketCreate",
                    "Account": self.seat_accounts[s_idx].address(),
                    "TicketCount": INITIAL_TICKET_COUNT
                }),
                fee_floor_drops: None,
                ticket_sequence: None,
                require_tes_success: true,
            })
            .collect();
        if let Err(err) = self.client.submit_raw_tx_wave(ticket_items) {
            for &s_idx in &replenish_indices {
                self.refresh_seat_ticket_pool_or_invalidate(s_idx);
            }
            return Err(err);
        }
        for &s_idx in &replenish_indices {
            if let Err(err) = self.seat_tickets[s_idx]
                .refresh_from_ledger(self.client, self.seat_accounts[s_idx].address())
            {
                self.seat_tickets[s_idx].invalidate();
                return Err(err);
            }
        }
        Ok(())
    }

    /// Borrow the Steward XRP reserve pool ledger.
    #[must_use]
    pub fn reserve_pool(&self) -> &StewardReservePool {
        &self.reserve_pool
    }

    /// Borrow the mutable Steward XRP reserve pool ledger.
    pub fn reserve_pool_mut(&mut self) -> &mut StewardReservePool {
        &mut self.reserve_pool
    }

    /// Borrow the recorded post-Sweep canonical `EngineState` SHA-256 digests.
    #[must_use]
    pub fn live_state_digests(&self) -> &[[u8; 32]] {
        &self.live_state_digests
    }

    /// Public seat-safe ledger verification summary shown on request in `league-tui`'s
    /// `[Verified on XRPL Ledger #...]` drawer.
    #[must_use]
    pub fn ledger_proof_view(&self, network_id: u32) -> league_seat_types::LedgerProofView {
        build_ledger_proof_view(
            self.last_observed_ledger,
            network_id,
            self.steward_account.address(),
            &self.table_domain_id,
            self.total_batches_verified,
            self.total_inner_legs_verified,
            self.logged_turns.last().map_or(0, |t| t.turn),
        )
    }

    /// Clone the Steward, seat, and Standing Regent signing keyring.
    pub fn keyring_clone(&self) -> Result<StewardKeyRing, StewardError> {
        let mut seat_accounts = Vec::with_capacity(self.seat_accounts.len());
        for acc in &self.seat_accounts {
            seat_accounts.push(acc.clone_ed25519()?);
        }
        let mut regent_accounts = Vec::with_capacity(self.regent_accounts.len());
        for reg in &self.regent_accounts {
            regent_accounts.push(match reg {
                Some(acc) => Some(acc.clone_ed25519()?),
                None => None,
            });
        }
        Ok(StewardKeyRing {
            steward_account: self.steward_account.clone_ed25519()?,
            seat_accounts,
            regent_accounts,
        })
    }

    /// Detach this Steward from its RPC client borrow so the caller can tear down and replace
    /// the underlying `xrpld` container before reconnecting via [`DisconnectedSteward::reconnect`].
    #[must_use]
    pub fn into_disconnected(self) -> DisconnectedSteward {
        DisconnectedSteward {
            keyring: StewardKeyRing {
                steward_account: self.steward_account,
                seat_accounts: self.seat_accounts,
                regent_accounts: self.regent_accounts,
            },
            archivist: self.archivist,
            reserve_pool: self.reserve_pool,
            last_observed_ledger: self.last_observed_ledger,
            last_genesis_hash: self.last_genesis_hash,
        }
    }

    /// Reconstruct a [`GameTableSteward`] on `client` strictly from serialized [`ArchivistMirror`]
    /// JSON bytes, a [`StewardKeyRing`], a [`StewardReservePool`], and the last observed ledger index.
    pub fn from_archivist_bytes(
        client: &'a C,
        archivist_json: &[u8],
        keyring: StewardKeyRing,
        reserve_pool: StewardReservePool,
        previous_ledger: u64,
    ) -> Result<Self, StewardError> {
        let archivist = ArchivistMirror::from_json_slice(archivist_json)?;
        Self::from_archivist_mirror(
            client,
            archivist,
            keyring,
            reserve_pool,
            previous_ledger,
            None,
        )
    }

    fn from_archivist_mirror(
        client: &'a C,
        archivist: ArchivistMirror,
        keyring: StewardKeyRing,
        reserve_pool: StewardReservePool,
        previous_ledger: u64,
        last_genesis_hash: Option<String>,
    ) -> Result<Self, StewardError> {
        let mat: MaterializedArchivistState = archivist.materialize()?;
        let n = usize::from(mat.engine.state().spec.seat_count);
        if keyring.seat_accounts.len() != n || keyring.regent_accounts.len() != n {
            return Err(StewardError::ArchivistIntegrity(
                "keyring seat/regent count mismatch during reconnect".into(),
            ));
        }
        if keyring.steward_account.address() != mat.steward_address {
            return Err(StewardError::ArchivistIntegrity(
                "keyring steward address mismatch during reconnect".into(),
            ));
        }
        for idx in 0..n {
            if keyring.seat_accounts[idx].address() != mat.seat_addresses[idx] {
                return Err(StewardError::ArchivistIntegrity(format!(
                    "keyring seat {idx} address mismatch during reconnect"
                )));
            }
        }

        let cred_currency = asset_currency_code(AssetId::Cred)?;
        let mut raw_currencies = Vec::with_capacity(n);
        let mut refined_currencies = Vec::with_capacity(n);
        for g in 0..mat.engine.state().spec.seat_count {
            raw_currencies.push(asset_currency_code(AssetId::Raw(g))?);
            refined_currencies.push(asset_currency_code(AssetId::Refined(g))?);
        }

        let native_escrows = mat
            .native_escrows
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    NativeEscrowRecord {
                        owner_seat: v.owner_seat,
                        dest_seat: v.dest_seat,
                        xrpl_sequence: v.xrpl_sequence,
                        condition_hex: v.condition_hex,
                        finish_after_ripple: v.finish_after_ripple,
                        cancel_after_ripple: v.cancel_after_ripple,
                        create_tx_hash: v.create_tx_hash,
                    },
                )
            })
            .collect();
        let native_checks = mat
            .native_checks
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    NativeCheckRecord {
                        drawer_seat: v.drawer_seat,
                        payee_seat: v.payee_seat,
                        amount_milli: v.amount_milli,
                        check_id: v.xrpl_check_id,
                        create_tx_hash: v.create_tx_hash,
                    },
                )
            })
            .collect();
        let current_turn = mat.engine.state().turn;
        let mut current_turn_commit_hashes = BTreeMap::<u8, String>::new();
        for ev in archivist.events() {
            match ev {
                ArchivistEvent::SeatCommitAccepted {
                    turn,
                    seat,
                    tx_hash,
                    commit_escrow: Some(_),
                    ..
                } if *turn == current_turn => {
                    current_turn_commit_hashes.insert(*seat, tx_hash.clone());
                }
                ArchivistEvent::SeatRevealAccepted { seat, .. } => {
                    current_turn_commit_hashes.remove(seat);
                }
                ArchivistEvent::PhoenixRehydrated { .. } => {
                    current_turn_commit_hashes.clear();
                }
                _ => {}
            }
        }
        let active_commit_escrows = mat
            .active_commit_escrows
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    CommitEscrowRecord {
                        sequence: v.sequence,
                        condition_hex: v.condition_hex,
                        fulfillment_hex: v.fulfillment_hex,
                        create_tx_hash: current_turn_commit_hashes.get(&k).cloned(),
                    },
                )
            })
            .collect();

        let firewall = MemoFirewall::from_parts(
            mat.steward_address,
            &mat.seat_addresses,
            mat.dropped_records,
        );
        let last_charter_holders = mat
            .active_charters
            .iter()
            .filter(|ch| ch.expires_turn >= current_turn)
            .map(|ch| (ch.role, ch.holder))
            .collect();
        let mut steward = Self {
            client,
            engine: mat.engine,
            layout_seed: mat.layout_seed,
            sealed_deal: mat.sealed_deal,
            mandate_commits: mat.mandate_commits,
            mandate_reveals: mat.mandate_reveals,
            steward_account: keyring.steward_account,
            seat_accounts: keyring.seat_accounts,
            regent_accounts: keyring.regent_accounts,
            steward_tickets: TicketPool::default(),
            seat_tickets: vec![TicketPool::default(); n],
            cred_currency,
            raw_currencies,
            refined_currencies,
            authority_flags: mat.authority_flags,
            table_domain_id: mat.table_domain_id,
            cartel_domain_ids: mat.cartel_domain_ids,
            cartel_member_credentials: mat.cartel_member_credentials,
            last_credit_tiers: mat.last_credit_tiers,
            last_identities: mat.last_identities,
            last_charter_holders,
            last_observed_ledger: previous_ledger.max(mat.last_observed_ledger),
            last_genesis_hash,
            last_oracle_update_time: 0,
            turn_span_ripple_secs: mat.turn_span_ripple_secs,
            window: mat.window,
            firewall,
            native_escrows,
            custody_escrows: mat.custody_escrows,
            native_checks,
            active_commit_escrows,
            turn_market_actions: mat.turn_market_actions,
            turn_cancel_lock_at: mat.turn_cancel_lock_at,
            turn_rejected_count: mat.turn_rejected_count,
            turn_commitments: mat.turn_commitments,
            turn_reveals: mat.turn_reveals,
            logged_turns: mat.logged_turns,
            live_state_digests: mat.live_state_digests,
            archivist,
            reserve_pool,
            total_batches_verified: mat.total_batches_verified,
            total_inner_legs_verified: mat.total_inner_legs_verified,
            total_post_lock_cancel_refusals: mat.total_post_lock_cancel_refusals,
        };

        // If the connected node still holds our table accounts (no wipe), refresh TicketPools.
        if steward.detect_wipe()?.is_none() {
            steward
                .steward_tickets
                .refresh_from_ledger(client, steward.steward_account.address())?;
            for (idx, acc) in steward.seat_accounts.iter().enumerate() {
                steward.seat_tickets[idx].refresh_from_ledger(client, acc.address())?;
            }
        }
        Ok(steward)
    }

    /// Probe the connected XRPL node for a ledger wipe or reset using `league_season`.
    pub fn detect_wipe(&self) -> Result<Option<WipeSignal>, StewardError> {
        let (observed_ledger, _) = self.client.validated_close_time()?;
        let authority_exists = match self.client.rpc_call(
            "account_info",
            json!({
                "account": self.steward_account.address(),
                "ledger_index": "validated"
            }),
        ) {
            Ok(_) => Some(true),
            Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            | Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
                if error == "actNotFound" =>
            {
                Some(false)
            }
            Err(err) => return Err(err),
        };
        Ok(detect_ledger_wipe(&WipeProbeInput {
            authority_address: self.steward_account.address(),
            authority_exists,
            previous_ledger: Some(self.last_observed_ledger),
            observed_ledger: Some(observed_ledger),
            previous_genesis_hash: self.last_genesis_hash.as_deref(),
            observed_genesis_hash: None,
        }))
    }

    /// Detect a ledger wipe via `league-season` and, if wiped, materialize the exact state from
    /// [`ArchivistMirror`] and run the 3-wave `BatchV1_1` + `TicketCreate` Phoenix rehydrator in
    /// `<= 3` `ledger_accept` closes, ending with a `0` milli-unit `account_lines` parity assertion.
    pub fn rehydrate_if_wiped(&mut self) -> Result<Option<PhoenixRehydrationReport>, StewardError> {
        let Some(wipe_signal) = self.detect_wipe()? else {
            return Ok(None);
        };
        let mat = self.archivist.materialize()?;
        let exec = execute_three_wave_phoenix(
            self.client,
            &wipe_signal,
            &mat,
            &self.steward_account,
            &self.seat_accounts,
            &self.regent_accounts,
            &mut self.reserve_pool,
        )?;
        let remapped_commit_create_hashes = exec.remapped_commit_create_hashes;
        let remapped_escrow_create_hashes = exec.remapped_escrow_create_hashes;
        let remapped_check_create_hashes = exec.remapped_check_create_hashes;
        let outcome = exec.outcome;

        self.engine = mat.engine;
        self.steward_tickets = exec.steward_tickets;
        self.seat_tickets = exec.seat_tickets;
        self.table_domain_id = outcome.new_table_domain_id.clone();
        self.cartel_domain_ids = outcome.remapped_cartel_domains.clone();
        self.cartel_member_credentials = self
            .engine
            .state()
            .domains
            .iter()
            .map(|d| (d.domain_id, d.members.clone()))
            .collect();
        self.last_credit_tiers = mat.last_credit_tiers;
        self.last_identities = mat.last_identities;
        self.last_observed_ledger = outcome.rehydrated_ledger;
        self.last_oracle_update_time = outcome.wave3_oracle_update_time;

        let current_turn = self.engine.state().turn;
        self.last_charter_holders = mat
            .active_charters
            .iter()
            .filter(|ch| ch.expires_turn >= current_turn)
            .map(|ch| (ch.role, ch.holder))
            .collect();
        self.native_escrows.clear();
        for (eid, esc) in mat.native_escrows {
            let new_seq = outcome
                .remapped_escrow_sequences
                .get(&eid)
                .copied()
                .unwrap_or(esc.xrpl_sequence);
            let (finish_after_ripple, cancel_after_ripple) = native_escrow_deadlines_ripple(
                outcome.rehydrated_ripple_close,
                current_turn,
                esc.finish_after_turn,
                esc.cancel_after_turn,
                self.turn_span_ripple_secs,
                self.engine.state().spec.drand_schedule,
            )?;
            self.native_escrows.insert(
                eid,
                NativeEscrowRecord {
                    owner_seat: esc.owner_seat,
                    dest_seat: esc.dest_seat,
                    xrpl_sequence: new_seq,
                    condition_hex: esc.condition_hex,
                    finish_after_ripple,
                    cancel_after_ripple,
                    create_tx_hash: remapped_escrow_create_hashes.get(&eid).cloned(),
                },
            );
        }
        self.custody_escrows = mat.custody_escrows;

        self.native_checks.clear();
        for (cid, chk) in mat.native_checks {
            let new_cid = outcome
                .remapped_check_ids
                .get(&cid)
                .cloned()
                .unwrap_or(chk.xrpl_check_id);
            self.native_checks.insert(
                cid,
                NativeCheckRecord {
                    drawer_seat: chk.drawer_seat,
                    payee_seat: chk.payee_seat,
                    amount_milli: chk.amount_milli,
                    check_id: new_cid,
                    create_tx_hash: remapped_check_create_hashes.get(&cid).cloned(),
                },
            );
        }

        self.active_commit_escrows.clear();
        for (seat, ce) in mat.active_commit_escrows {
            let new_seq = outcome
                .remapped_commit_sequences
                .get(&seat)
                .copied()
                .unwrap_or(ce.sequence);
            self.active_commit_escrows.insert(
                seat,
                CommitEscrowRecord {
                    sequence: new_seq,
                    condition_hex: ce.condition_hex,
                    fulfillment_hex: ce.fulfillment_hex,
                    create_tx_hash: remapped_commit_create_hashes.get(&seat).cloned(),
                },
            );
        }

        self.turn_market_actions = mat.turn_market_actions;
        self.turn_cancel_lock_at = mat.turn_cancel_lock_at;
        self.turn_rejected_count = mat.turn_rejected_count;
        self.turn_commitments = mat.turn_commitments;
        self.turn_reveals = mat.turn_reveals;
        self.logged_turns = mat.logged_turns;
        self.live_state_digests = mat.live_state_digests;
        self.total_batches_verified = mat
            .total_batches_verified
            .saturating_add(outcome.total_batches_verified);
        self.total_inner_legs_verified = mat
            .total_inner_legs_verified
            .saturating_add(outcome.total_inner_legs_verified);
        self.total_post_lock_cancel_refusals = mat.total_post_lock_cancel_refusals;

        let schedule = self.engine.state().spec.drand_schedule.ok_or_else(|| {
            StewardError::Protocol("missing drand_schedule on active Game engine".into())
        })?;
        let new_window = build_turn_window(
            current_turn,
            outcome.rehydrated_ripple_close,
            self.turn_span_ripple_secs,
            self.engine.state().spec.cancel_lock_bps,
            schedule,
        )?;
        self.window = new_window;

        self.archivist.append(ArchivistEvent::PhoenixRehydrated {
            at_turn: current_turn,
            wipe_code: outcome.wipe_code.clone(),
            previous_ledger: outcome.previous_ledger,
            fresh_boot_ledger: outcome.fresh_boot_ledger,
            rehydrated_ledger: outcome.rehydrated_ledger,
            ledger_closes_used: outcome.ledger_closes_used,
            new_table_domain_id: outcome.new_table_domain_id.clone(),
            remapped_cartel_domains: outcome.remapped_cartel_domains.clone(),
            remapped_escrow_sequences: outcome.remapped_escrow_sequences.clone(),
            remapped_check_ids: outcome.remapped_check_ids.clone(),
            remapped_commit_sequences: outcome.remapped_commit_sequences.clone(),
            remapped_escrow_create_hashes,
            remapped_check_create_hashes,
            new_window,
            wave_batches_verified: outcome.total_batches_verified,
            wave_inner_legs_verified: outcome.total_inner_legs_verified,
        })?;

        self.assert_account_lines_parity()?;

        Ok(Some(PhoenixRehydrationReport {
            wipe_code: outcome.wipe_code.clone(),
            phoenix: outcome,
            active_window: new_window,
            turn: current_turn,
        }))
    }

    /// Borrow the underlying checked [`StewardLedgerClient`].
    #[must_use]
    pub fn client(&self) -> &'a C {
        self.client
    }

    /// Current turn index (`1..=32`).
    #[must_use]
    pub fn turn(&self) -> u8 {
        self.engine.state().turn
    }

    /// Current turn phase (`TalkAndMarket`, `Commit`, `Reveal`, `AwaitingMandateReveal`, `Completed`).
    #[must_use]
    pub fn phase(&self) -> TurnPhase {
        self.engine.state().phase
    }

    /// Current turn's validated `xrpld` ledger-time window.
    #[must_use]
    pub fn current_window(&self) -> StewardTurnWindow {
        self.window
    }

    /// Configured per-turn `xrpld` ledger `close_time` span in Ripple seconds.
    #[must_use]
    pub const fn turn_span_ripple_secs(&self) -> u64 {
        self.turn_span_ripple_secs
    }

    /// Whether `seat` has already submitted an accepted Phase-2 commitment on the active turn.
    #[must_use]
    pub fn has_seat_commitment(&self, seat: u8) -> bool {
        self.turn_commitments.contains_key(&seat)
    }

    /// Whether `seat` has already submitted an accepted Phase-2 reveal on the active turn.
    #[must_use]
    pub fn has_seat_reveal(&self, seat: u8) -> bool {
        self.turn_reveals.contains_key(&seat)
    }

    /// Re-anchors Turn 1's XRPL window and optional `drand` Turn-1 cutoff once all seats finish
    /// joining, preserving any Turn-1 mandate commits and market actions while syncing `ArchivistMirror`.
    pub fn sync_turn_1_anchor(
        &mut self,
        anchored_ledger_index: u64,
        anchored_ripple_close: u64,
        anchored_turn_1_close_unix: Option<u64>,
    ) -> Result<(), StewardError> {
        let state_now = self.engine.state();
        if state_now.turn != 1
            || state_now.phase != TurnPhase::TalkAndMarket
            || !self.turn_commitments.is_empty()
            || !self.logged_turns.is_empty()
        {
            return Err(StewardError::Protocol(
                "sync_turn_1_anchor requires un-committed Turn 1 in TalkAndMarket".into(),
            ));
        }
        let mut schedule = state_now.spec.drand_schedule.ok_or_else(|| {
            StewardError::Protocol("missing drand_schedule on active Game engine".into())
        })?;
        if let Some(t1_close) = anchored_turn_1_close_unix {
            schedule.turn_1_close_unix = t1_close;
            schedule.validate()?;
            let mut new_spec = state_now.spec.clone();
            new_spec.drand_schedule = Some(schedule);
            let n = usize::from(new_spec.seat_count);
            let mut rebuilt = TurnEngine::new(new_spec)?;
            for (s_idx, commit_opt) in self.mandate_commits.iter().enumerate().take(n) {
                if let Some(commit) = commit_opt {
                    rebuilt.submit_mandate_commitment(Seat(s_idx as u8), *commit)?;
                } else if let Some(reveal) = self.sealed_deal.seat_reveals.get(s_idx) {
                    let computed = compute_mandate_commitment(
                        rebuilt.state().table_id,
                        Seat(s_idx as u8),
                        reveal,
                    )?;
                    rebuilt.submit_mandate_commitment(Seat(s_idx as u8), computed)?;
                }
            }
            for (idx, act) in self.turn_market_actions.iter().enumerate() {
                if self.turn_cancel_lock_at == Some(idx as u32) && !rebuilt.state().cancel_locked {
                    rebuilt.begin_cancel_lock()?;
                }
                let _ = rebuilt.apply_market_action(act.clone());
            }
            if self.turn_cancel_lock_at == Some(self.turn_market_actions.len() as u32)
                && !rebuilt.state().cancel_locked
            {
                rebuilt.begin_cancel_lock()?;
            }
            self.engine = rebuilt;
        }
        let window = build_turn_window(
            1,
            anchored_ripple_close,
            self.turn_span_ripple_secs,
            self.engine.state().spec.cancel_lock_bps,
            schedule,
        )?;
        self.window = window;
        self.last_observed_ledger = self.last_observed_ledger.max(anchored_ledger_index);
        self.archivist.append(ArchivistEvent::Turn1Anchored {
            turn: 1,
            turn_1_close_unix: anchored_turn_1_close_unix,
            window,
            ledger_index: anchored_ledger_index,
        })?;
        Ok(())
    }

    /// Whether `cancel_lock` is currently engaged on `TurnEngine`.
    #[must_use]
    pub fn is_cancel_locked(&self) -> bool {
        self.engine.state().cancel_locked
    }

    /// Verified `AccountRoot.Flags` bitmask on Authority.
    #[must_use]
    pub fn authority_flags(&self) -> u32 {
        self.authority_flags
    }

    /// Active table `PermissionedDomain` 64-hex ID.
    #[must_use]
    pub fn table_domain_id(&self) -> &str {
        &self.table_domain_id
    }

    /// Steward issuing account.
    #[must_use]
    pub fn steward_account(&self) -> &StandAloneAccount {
        &self.steward_account
    }

    /// Seat `idx` XRPL account (`0..seat_count`).
    #[must_use]
    pub fn seat_account(&self, idx: u8) -> Option<&StandAloneAccount> {
        self.seat_accounts.get(usize::from(idx))
    }

    /// Standing Regent delegate XRPL account for `idx`, if configured.
    #[must_use]
    pub fn regent_account(&self, idx: u8) -> Option<&StandAloneAccount> {
        self.regent_accounts
            .get(usize::from(idx))
            .and_then(Option::as_ref)
    }

    /// Borrow the `MemoData` ingress firewall (including sanitized drop telemetry).
    #[must_use]
    pub fn firewall(&self) -> &MemoFirewall {
        &self.firewall
    }

    /// Borrow the mutable `MemoData` ingress firewall for direct adversarial probing.
    pub fn firewall_mut(&mut self) -> &mut MemoFirewall {
        &mut self.firewall
    }

    /// Current remaining tickets in Steward's local `TicketPool`.
    #[must_use]
    pub fn steward_tickets_remaining(&self) -> usize {
        self.steward_tickets.remaining()
    }

    /// Current remaining tickets in seat `idx`'s local `TicketPool`.
    #[must_use]
    pub fn seat_tickets_remaining(&self, idx: u8) -> usize {
        self.seat_tickets
            .get(usize::from(idx))
            .map_or(0, TicketPool::remaining)
    }

    /// Concrete [`TableId`] bound to this table.
    #[must_use]
    pub fn table_id(&self) -> TableId {
        self.engine.state().table_id
    }

    /// Seat count (`4..=6`) for this table.
    #[must_use]
    pub fn seat_count(&self) -> u8 {
        self.engine.state().spec.seat_count
    }

    /// Disclosed identity per seat (`0..seat_count`).
    #[must_use]
    pub fn seat_identities(&self) -> Vec<SeatIdentity> {
        self.engine
            .state()
            .seats
            .iter()
            .map(|s| s.identity)
            .collect()
    }

    /// Whether `seat` is configured with an active Standing Regent (`RegentDoctrine`) and delegate key.
    #[must_use]
    pub fn seat_has_regent(&self, seat: u8) -> bool {
        let idx = usize::from(seat);
        self.engine
            .state()
            .spec
            .seats
            .get(idx)
            .is_some_and(|s| s.regent.is_some())
            && self.regent_accounts.get(idx).is_some_and(Option::is_some)
    }

    /// Consecutive missed turns currently tracked by `TurnEngine` for `seat`.
    #[must_use]
    pub fn seat_consecutive_misses(&self, seat: u8) -> u8 {
        self.engine
            .state()
            .seats
            .get(usize::from(seat))
            .map_or(0, |s| s.consecutive_misses)
    }

    /// Public redacted table specification (`PublicTableSpec`).
    #[must_use]
    pub fn public_spec(&self) -> PublicTableSpec {
        let s = &self.engine.state().spec;
        self.engine.observe_seat(Seat(0)).map_or_else(
            |_| PublicTableSpec {
                table_id: s.table_id,
                mode: s.mode,
                seat_count: s.seat_count,
                seats: s.seats.clone(),
                projects: s.projects.clone(),
                closing_hazard_bps: s.closing_hazard_bps,
                mandate_deck: s.mandate_deck.clone(),
                drand_schedule: s.drand_schedule,
                eval_vrf_pubkey: s.eval_vrf_pubkey,
                town_import_premium_bps: s.town_import_premium_bps,
                works_stipend_per_unit_cred: s.works_stipend_per_unit_cred,
                mandate_alpha_bps: s.mandate_alpha_bps,
                cancel_lock_bps: s.cancel_lock_bps,
                wash_round_trip_min_units: s.wash_round_trip_min_units,
                wash_freeze_bond_cred: s.wash_freeze_bond_cred,
                wash_freeze_bounty_cred: s.wash_freeze_bounty_cred,
            },
            |obs| obs.spec,
        )
    }

    /// Builds a per-seat authenticated [`RemoteSeatObservationEnvelope`] carrying strictly `seat`'s
    /// own public preview state, forecasts, auditor hints, swept receipts, mandate commitment, and
    /// own dealt Turn-1 [`MandateReveal`] (verified client-side by `ClubHost::observe_remote_seat`).
    pub fn remote_seat_observation_envelope(
        &self,
        seat: u8,
    ) -> Result<RemoteSeatObservationEnvelope, StewardError> {
        let obs = self.engine.observe_seat(Seat(seat))?;
        let idx = usize::from(seat);
        let mandate_commitment = self
            .mandate_commits
            .get(idx)
            .and_then(|c| *c)
            .unwrap_or(league_core::CommitmentHash([0u8; 32]));
        let (own_mandate, own_mandate_salt_hex) =
            match self.mandate_reveals.get(idx).and_then(Option::as_ref) {
                Some(rev) => (Some(rev.mandate), Some(hex::encode(rev.salt.0))),
                None => (None, None),
            };
        Ok(RemoteSeatObservationEnvelope {
            preview: obs.to_public_preview_state(),
            public_forecasts: obs.public_forecasts.clone(),
            auditor_hints: obs.auditor_hints().to_vec(),
            public_receipts: obs.public_receipts.clone(),
            mandate_commitment,
            own_mandate,
            own_mandate_salt_hex,
        })
    }

    /// Read live validated `account_lines` balances in integer milli-units for `seat`.
    pub fn read_seat_balances_milli(
        &self,
        seat: u8,
    ) -> Result<BTreeMap<String, Units>, StewardError> {
        let seat_acc = self
            .seat_accounts
            .get(usize::from(seat))
            .ok_or(StewardError::Engine(EngineError::InvalidSeat(seat)))?;
        let lines = self.client.account_lines(seat_acc.address())?;
        let mut map = BTreeMap::new();
        for line in lines {
            if line.account == self.steward_account.address() {
                map.insert(line.currency, parse_iou_milli_exact(&line.balance)?);
            }
        }
        Ok(map)
    }

    /// Check the latest validated `xrpld` ledger header, enforcing `ledger_went_backwards` and
    /// engaging `TurnEngine::begin_cancel_lock` solely when validated `close_time >= lock_ripple_close`.
    pub fn observe_validated_header(&mut self) -> Result<(u64, u64), StewardError> {
        let (ledger_seq, ripple_close) = self.client.validated_close_time()?;
        if ledger_went_backwards(Some(self.last_observed_ledger), Some(ledger_seq)) {
            return Err(StewardError::LedgerRewind {
                previous_ledger: self.last_observed_ledger,
                observed_ledger: ledger_seq,
            });
        }
        self.last_observed_ledger = self.last_observed_ledger.max(ledger_seq);
        if ripple_close >= self.window.lock_ripple_close {
            let _ = self.engage_cancel_lock_at_ledger(ledger_seq, ripple_close)?;
        }
        Ok((ledger_seq, ripple_close))
    }

    /// Engages Phase-1 `cancel_lock` on `TurnEngine` and records `ArchivistEvent::CancelLockEngaged`
    /// when anchored to a validated XRPL ledger header `(ledger_seq, ripple_close)`.
    ///
    /// Returns `Ok(true)` if `cancel_lock` transitioned from unlocked to locked, or `Ok(false)` if
    /// already locked, outside `TalkAndMarket`, or `cancel_lock_bps == 0`.
    pub fn engage_cancel_lock_at_ledger(
        &mut self,
        ledger_seq: u64,
        ripple_close: u64,
    ) -> Result<bool, StewardError> {
        if self.engine.state().phase == TurnPhase::TalkAndMarket
            && !self.engine.state().cancel_locked
            && self.engine.state().spec.cancel_lock_bps > 0
        {
            self.engine.begin_cancel_lock()?;
            if self.turn_cancel_lock_at.is_none() {
                let lock_idx = self.turn_market_actions.len() as u32;
                self.turn_cancel_lock_at = Some(lock_idx);
                self.archivist.append(ArchivistEvent::CancelLockEngaged {
                    turn: self.engine.state().turn,
                    cancel_lock_at: lock_idx,
                    ledger_index: ledger_seq,
                    ripple_close,
                })?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Advance the ledger (via `ledger_accept` in stand-alone mode, or polling validated close time
    /// on consensus Testnet) until validated `close_time` reaches the active turn's
    /// `lock_ripple_close`, then verify `cancel_lock` engages from `close_time`.
    pub fn advance_to_cancel_lock(&mut self) -> Result<u64, StewardError> {
        let (_, ripple_close) = self.observe_validated_header()?;
        if ripple_close >= self.window.lock_ripple_close {
            return Ok(ripple_close);
        }
        let _ = self
            .client
            .wait_until_close_time(self.window.lock_ripple_close)?;
        let (_, final_close) = self.observe_validated_header()?;
        Ok(final_close)
    }

    /// Submit one Phase-1 [`MarketAction`] onto `TurnEngine` and mirror custody/escrows/checks onto
    /// `xrpld`. Refuses post-lock `CancelOffer` with [`StewardError::CancelLocked`] and zero
    /// ledger refund (`100%` refusal).
    pub fn submit_market_action(&mut self, action: MarketAction) -> Result<(), StewardError> {
        let seat_idx = action_actor_seat(&action);
        let turn = self.engine.state().turn;
        if self.turn_market_action_count_for_seat(seat_idx) >= MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN
        {
            return Err(StewardError::Protocol(format!(
                "seat {seat_idx} exceeded per-turn market action limit ({MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN}) on turn {turn}; submit Phase-2 bundle or wait for the next turn"
            )));
        }
        let (_, ripple_close) = self.observe_validated_header()?;
        let was_locked = self.engine.state().cancel_locked;

        // Snapshot affected seat balances & existing objects before engine mutation so ledger legs
        // match exact TurnEngine deltas.
        let pre_seat = self
            .engine
            .state()
            .seats
            .get(usize::from(seat_idx))
            .cloned();
        let offer_before = match &action {
            MarketAction::CancelOffer { offer_id, .. } => {
                self.engine.state().offers.get(offer_id).cloned()
            }
            _ => None,
        };
        let escrow_before = match &action {
            MarketAction::CancelExpiredEscrow { escrow_id, .. } => {
                self.engine.state().escrows.get(escrow_id).cloned()
            }
            _ => None,
        };
        let next_escrow_id = self.engine.state().next_escrow_id;
        let next_check_id = self.engine.state().next_check_id;

        let prev_engine = self.engine.clone();
        let prev_actions_len = self.turn_market_actions.len();
        let prev_rejected_count = self.turn_rejected_count;
        let prev_native_escrows = self.native_escrows.clone();
        let prev_custody_escrows = self.custody_escrows.clone();
        let prev_native_checks = self.native_checks.clone();
        let prev_batches_verified = self.total_batches_verified;
        let prev_inner_legs_verified = self.total_inner_legs_verified;

        self.turn_market_actions.push(action.clone());
        if let Err(err) = self.engine.apply_market_action(action.clone()) {
            self.turn_rejected_count += 1;
            let is_cancel_lock = matches!(err, EngineError::CancelLocked);
            if let Err(arch_err) = self.archivist.append(ArchivistEvent::MarketActionRejected {
                turn,
                action,
                post_lock_cancel_refused: is_cancel_lock,
            }) {
                self.engine = prev_engine;
                self.turn_market_actions.truncate(prev_actions_len);
                self.turn_rejected_count = prev_rejected_count;
                return Err(arch_err);
            }
            if is_cancel_lock {
                self.total_post_lock_cancel_refusals += 1;
                let logical_close = self.map_ripple_to_table_unix(ripple_close);
                return Err(StewardError::CancelLocked {
                    turn,
                    close_unix: logical_close,
                    lock_unix: self.window.lock_unix,
                });
            }
            return Err(StewardError::Engine(err));
        }

        if let Err(err) = self.execute_accepted_market_action_xrpl(
            turn,
            ripple_close,
            next_escrow_id,
            next_check_id,
            pre_seat.as_ref(),
            offer_before.as_ref(),
            escrow_before.as_ref(),
            was_locked,
            action,
        ) {
            self.engine = prev_engine;
            self.turn_market_actions.truncate(prev_actions_len);
            self.turn_rejected_count = prev_rejected_count;
            self.native_escrows = prev_native_escrows;
            self.custody_escrows = prev_custody_escrows;
            self.native_checks = prev_native_checks;
            self.total_batches_verified = prev_batches_verified;
            self.total_inner_legs_verified = prev_inner_legs_verified;
            return Err(err);
        }
        if let Err(err @ StewardError::LedgerRewind { .. }) = self.observe_validated_header() {
            return Err(err);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_accepted_market_action_xrpl(
        &mut self,
        turn: u8,
        ripple_close: u64,
        next_escrow_id: u64,
        next_check_id: u64,
        pre_seat: Option<&league_core::SeatState>,
        offer_before: Option<&league_core::CredOffer>,
        escrow_before: Option<&league_core::TokenEscrowVault>,
        was_locked: bool,
        action: MarketAction,
    ) -> Result<(), StewardError> {
        let mut opened_native_escrow = None;
        let mut closed_native_escrow_id = None;
        let mut opened_native_check = None;
        let mut closed_native_check_id = None;
        let mut batches_verified_delta = 0_usize;
        let mut inner_legs_verified_delta = 0_usize;

        match action.clone() {
            MarketAction::PostOffer { seat, .. } => {
                if let Some(before) = pre_seat {
                    self.mirror_seat_free_delta_after_action(seat, before)?;
                }
            }
            MarketAction::CancelOffer { seat, .. } => {
                debug_assert!(!was_locked);
                let _ = offer_before;
                if let Some(before) = pre_seat {
                    self.mirror_seat_free_delta_after_action(seat, before)?;
                }
            }
            MarketAction::TownImport { seat, good, amount } => {
                if let Some(before) = pre_seat {
                    let after = &self.engine.state().seats[usize::from(seat)];
                    let cred_spent = before.cred - after.cred;
                    let goods_gained = match good {
                        AssetId::Raw(g) => after.raw[usize::from(g)] - before.raw[usize::from(g)],
                        AssetId::Refined(m) => {
                            after.refined[usize::from(m)] - before.refined[usize::from(m)]
                        }
                        AssetId::Cred => amount,
                    };
                    let good_code = asset_currency_code(good)?;
                    let seat_addr = self.seat_accounts[usize::from(seat)].address();
                    let legs = vec![
                        clawback_iou_json(
                            self.steward_account.address(),
                            seat_addr,
                            &self.cred_currency,
                            cred_spent,
                        )?,
                        payment_iou_json(
                            self.steward_account.address(),
                            seat_addr,
                            self.steward_account.address(),
                            &good_code,
                            goods_gained,
                        )?,
                    ];
                    let res = self.submit_steward_batch(legs)?;
                    self.total_batches_verified += 1;
                    self.total_inner_legs_verified += res.inners.len();
                    batches_verified_delta = 1;
                    inner_legs_verified_delta = res.inners.len();
                }
            }
            MarketAction::CreateEscrow { seat, escrow } => {
                let use_native = escrow.condition_hash.is_some()
                    && escrow.bond.is_none()
                    && escrow.asset == AssetId::Cred;
                if use_native {
                    let Some(cond_bytes) = escrow.condition_hash else {
                        return Err(StewardError::Protocol("missing condition_hash".into()));
                    };
                    let cond_hex = der_preimage_condition_from_digest(&cond_bytes.0);
                    let dest_addr = self.seat_accounts[usize::from(escrow.destination)]
                        .address()
                        .to_string();
                    let val = format_milli_units(escrow.amount)?;
                    let (finish_after_ripple, cancel_after_ripple) =
                        native_escrow_deadlines_ripple(
                            ripple_close,
                            turn,
                            escrow.finish_after_turn,
                            escrow.cancel_after_turn,
                            self.turn_span_ripple_secs,
                            self.engine.state().spec.drand_schedule,
                        )?;
                    let mut fields = json!({
                        "Amount": {
                            "currency": self.cred_currency,
                            "issuer": self.steward_account.address(),
                            "value": val
                        },
                        "Destination": dest_addr,
                        "Condition": cond_hex,
                        "CancelAfter": u32::try_from(cancel_after_ripple)
                            .map_err(|_| StewardError::Protocol("CancelAfter overflow".into()))?
                    });
                    if let Some(fa) = finish_after_ripple {
                        fields["FinishAfter"] =
                            Value::from(u32::try_from(fa).map_err(|_| {
                                StewardError::Protocol("FinishAfter overflow".into())
                            })?);
                    }
                    let s_idx = usize::from(seat);
                    self.seat_tickets[s_idx].ensure_headroom(
                        self.client,
                        &self.seat_accounts[s_idx],
                        TICKET_REPLENISH_THRESHOLD,
                        INITIAL_TICKET_COUNT,
                    )?;
                    let ticket = self.seat_tickets[s_idx].pop();
                    let (xrpl_seq, create_tx_hash, _) = match submit_escrow_create(
                        self.client,
                        &self.seat_accounts[s_idx],
                        fields,
                        ticket,
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                            return Err(err);
                        }
                    };
                    self.native_escrows.insert(
                        next_escrow_id,
                        NativeEscrowRecord {
                            owner_seat: seat,
                            dest_seat: escrow.destination,
                            xrpl_sequence: xrpl_seq,
                            condition_hex: cond_hex.clone(),
                            finish_after_ripple,
                            cancel_after_ripple,
                            create_tx_hash: Some(create_tx_hash.clone()),
                        },
                    );
                    opened_native_escrow = Some(MirroredNativeEscrow {
                        escrow_id: next_escrow_id,
                        owner_seat: seat,
                        dest_seat: escrow.destination,
                        amount_milli: escrow.amount,
                        xrpl_sequence: xrpl_seq,
                        condition_hex: cond_hex,
                        finish_after_turn: escrow.finish_after_turn,
                        cancel_after_turn: escrow.cancel_after_turn,
                        finish_after_ripple,
                        cancel_after_ripple,
                        create_tx_hash: Some(create_tx_hash),
                    });
                } else {
                    self.custody_escrows.insert(next_escrow_id);
                    if let Some(before) = pre_seat {
                        self.mirror_seat_free_delta_after_action(seat, before)?;
                    }
                }
            }
            MarketAction::CancelExpiredEscrow { seat, escrow_id } => {
                if let Some(rec) = self.native_escrows.get(&escrow_id).cloned() {
                    let (_, now_close) = self.client.validated_close_time()?;
                    if now_close <= rec.cancel_after_ripple {
                        let _ = self
                            .client
                            .wait_until_close_time(rec.cancel_after_ripple.saturating_add(1))?;
                    }
                    let res = submit_escrow_cancel(
                        self.client,
                        &self.seat_accounts[usize::from(seat)],
                        self.seat_accounts[usize::from(rec.owner_seat)].address(),
                        rec.xrpl_sequence,
                        None,
                    )?;
                    if res != "tesSUCCESS"
                        && !(res == "tecNO_TARGET"
                            && self.verify_native_escrow_absent_after_create(&rec)?)
                    {
                        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                            tx_type: "EscrowCancel".to_string(),
                            result: res,
                        }));
                    }
                    self.native_escrows.remove(&escrow_id);
                    closed_native_escrow_id = Some(escrow_id);
                } else {
                    let _ = escrow_before;
                    self.custody_escrows.remove(&escrow_id);
                    if let Some(before) = pre_seat {
                        self.mirror_seat_free_delta_after_action(seat, before)?;
                    }
                }
            }
            MarketAction::CreateCheck { seat, check } => {
                let currency = asset_currency_code(check.asset)?;
                let dest_addr = self.seat_accounts[usize::from(check.payee)]
                    .address()
                    .to_string();
                let exp_ripple = native_check_expiration_ripple(
                    ripple_close,
                    turn,
                    check.expiration_turn,
                    self.turn_span_ripple_secs,
                    self.engine.state().spec.drand_schedule,
                )?;
                let (check_id, create_tx_hash) = submit_check_create_with_hash(
                    self.client,
                    &self.seat_accounts[usize::from(seat)],
                    &dest_addr,
                    self.steward_account.address(),
                    &currency,
                    check.send_max,
                    Some(exp_ripple),
                )?;
                self.native_checks.insert(
                    next_check_id,
                    NativeCheckRecord {
                        drawer_seat: seat,
                        payee_seat: check.payee,
                        amount_milli: check.send_max,
                        check_id: check_id.clone(),
                        create_tx_hash: Some(create_tx_hash.clone()),
                    },
                );
                opened_native_check = Some(MirroredNativeCheck {
                    check_id_engine: next_check_id,
                    drawer_seat: seat,
                    payee_seat: check.payee,
                    currency,
                    amount_milli: check.send_max,
                    due_turn: check.due_turn,
                    expiration_turn: check.expiration_turn,
                    xrpl_check_id: check_id,
                    create_tx_hash: Some(create_tx_hash),
                });
            }
            MarketAction::CancelCheck { seat, check_id } => {
                if let Some(rec) = self.native_checks.get(&check_id).cloned() {
                    let res = submit_check_cancel(
                        self.client,
                        &self.seat_accounts[usize::from(seat)],
                        &rec.check_id,
                    )?;
                    if res != "tesSUCCESS"
                        && !((res == "tecNO_TARGET" || res == "tecNO_ENTRY")
                            && self.verify_native_check_absent_after_create(&rec)?)
                    {
                        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                            tx_type: "CheckCancel".to_string(),
                            result: res,
                        }));
                    }
                    self.native_checks.remove(&check_id);
                    closed_native_check_id = Some(check_id);
                }
            }
            MarketAction::FlagWashFreeze { inspector, .. } => {
                if let Some(before) = pre_seat {
                    self.mirror_seat_free_delta_after_action(inspector, before)?;
                }
            }
            MarketAction::RecordIntentPledge { .. } | MarketAction::StandForOffice { .. } => {}
        }

        self.archivist
            .append(ArchivistEvent::MarketActionAccepted {
                turn,
                action,
                opened_native_escrow,
                closed_native_escrow_id,
                opened_native_check,
                closed_native_check_id,
                batches_verified_delta,
                inner_legs_verified_delta,
            })?;
        Ok(())
    }

    /// Advance `TurnEngine` from `TalkAndMarket` into `Commit`.
    pub fn advance_to_commit(&mut self) -> Result<(), StewardError> {
        let _ = self.observe_validated_header()?;
        let turn = self.engine.state().turn;
        self.engine.advance_to_commit()?;
        self.archivist
            .append(ArchivistEvent::AdvancedToCommit { turn })?;
        Ok(())
    }

    /// Submit a live 1-drop `PREIMAGE-SHA-256` `EscrowCreate` commit transaction on `xrpld` with
    /// `MemoData` carrying the 64-hex SHA-256 commitment (`MemoType = "ml.commit.v2"`), then feed
    /// the validated transaction through [`MemoFirewall`] and validated `close_time` check before
    /// recording in `TurnEngine`.
    pub fn submit_seat_commit_via_xrpld(
        &mut self,
        seat: u8,
        commitment: CommitmentHash,
        commit_preimage: [u8; 32],
    ) -> Result<VerifiedCommitIngress, StewardError> {
        let s_idx = usize::from(seat);
        let (_, now_close) = self.observe_validated_header()?;
        let seat_acc = self
            .seat_accounts
            .get(s_idx)
            .ok_or(StewardError::Engine(EngineError::InvalidSeat(seat)))?;
        let (cond_hex, fulfil_hex) =
            league_standalone::conformance::preimage_sha256_condition_and_fulfillment(
                &commit_preimage,
            );
        let cancel_after = commit_escrow_cancel_after_ripple(
            now_close,
            self.turn_span_ripple_secs,
            self.engine.state().spec.drand_schedule,
        )?;
        let memos = encode_commit_memos_json(commitment);
        self.seat_tickets[s_idx].ensure_headroom(
            self.client,
            seat_acc,
            TICKET_REPLENISH_THRESHOLD,
            INITIAL_TICKET_COUNT,
        )?;
        let ticket = self.seat_tickets[s_idx].pop();
        let (seq, tx_hash, _) = match submit_escrow_create(
            self.client,
            seat_acc,
            json!({
                "Amount": "1",
                "Destination": seat_acc.address(),
                "Condition": cond_hex,
                "CancelAfter": cancel_after,
                "Memos": memos
            }),
            ticket,
        ) {
            Ok(res) => res,
            Err(err) => {
                self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                return Err(err);
            }
        };

        // Retrieve validated transaction by exact tx_hash from XRPL so concurrent
        // same-account transactions cannot race `account_tx(limit: 1)`.
        let tx_reply = self.client.lookup_tx(&tx_hash)?;
        if tx_reply.get("validated").and_then(Value::as_bool) != Some(true) {
            return Err(StewardError::Protocol(
                "commit transaction is not validated".into(),
            ));
        }
        let mut tx_json = tx_reply
            .get("tx_json")
            .or_else(|| tx_reply.get("tx"))
            .cloned()
            .unwrap_or_else(|| tx_reply.clone());
        if tx_json.get("hash").is_none() {
            tx_json["hash"] = tx_reply
                .get("hash")
                .cloned()
                .unwrap_or(Value::String(tx_hash));
        }
        let tx_close_ripple = self
            .client
            .validated_close_time()
            .map_or(now_close, |(_, c)| c);

        let verified = self.ingest_commit_tx_with_escrow(
            &tx_json,
            tx_close_ripple,
            Some(MirroredCommitEscrow {
                seat,
                sequence: seq,
                condition_hex: cond_hex.clone(),
                fulfillment_hex: fulfil_hex.clone(),
            }),
        )?;
        self.active_commit_escrows.insert(
            seat,
            CommitEscrowRecord {
                sequence: seq,
                condition_hex: cond_hex,
                fulfillment_hex: fulfil_hex,
                create_tx_hash: Some(verified.tx_hash.clone()),
            },
        );
        Ok(verified)
    }

    /// Pass an arbitrary validated `xrpld` transaction JSON through [`MemoFirewall`] and validated
    /// `commit_close_ripple` check before admitting it to `TurnEngine::submit_order_commitment`.
    pub fn ingest_commit_tx(
        &mut self,
        tx_json: &Value,
        validated_tx_ripple_close: u64,
    ) -> Result<VerifiedCommitIngress, StewardError> {
        self.ingest_commit_tx_with_escrow(tx_json, validated_tx_ripple_close, None)
    }

    fn ingest_commit_tx_with_escrow(
        &mut self,
        tx_json: &Value,
        validated_tx_ripple_close: u64,
        commit_escrow: Option<MirroredCommitEscrow>,
    ) -> Result<VerifiedCommitIngress, StewardError> {
        let verified = match self.firewall.inspect_tx(tx_json) {
            Ok(v) => v,
            Err(rec) => {
                self.archivist.append(ArchivistEvent::FirewallDropped {
                    record: rec.clone(),
                })?;
                return Err(StewardError::FirewallDropped(rec));
            }
        };
        let logical_close = self.map_ripple_to_table_unix(validated_tx_ripple_close);
        if validated_tx_ripple_close > self.window.commit_close_ripple {
            return Err(StewardError::CommitWindowClosed {
                turn: self.engine.state().turn,
                close_unix: logical_close,
                deadline_unix: self.window.commit_close_unix,
            });
        }
        let turn = self.engine.state().turn;
        self.engine
            .submit_order_commitment(Seat(verified.seat), verified.commitment)?;
        self.turn_commitments
            .insert(verified.seat, verified.commitment);
        self.archivist.append(ArchivistEvent::SeatCommitAccepted {
            turn,
            seat: verified.seat,
            commitment: verified.commitment,
            tx_hash: verified.tx_hash.clone(),
            commit_escrow,
        })?;
        Ok(verified)
    }

    /// Advance `TurnEngine` from `Commit` to `Reveal`.
    pub fn advance_to_reveal(&mut self) -> Result<(), StewardError> {
        let _ = self.observe_validated_header()?;
        let turn = self.engine.state().turn;
        self.engine.advance_to_reveal()?;
        self.archivist
            .append(ArchivistEvent::AdvancedToReveal { turn })?;
        Ok(())
    }

    fn record_validated_seat_reveal(
        &mut self,
        seat: u8,
        reveal: OrderReveal,
    ) -> Result<(), StewardError> {
        let turn = self.engine.state().turn;
        self.engine
            .submit_order_reveal(Seat(seat), reveal.clone())?;
        self.active_commit_escrows.remove(&seat);
        self.turn_reveals.insert(seat, reveal.clone());
        self.archivist
            .append(ArchivistEvent::SeatRevealAccepted { turn, seat, reveal })?;
        Ok(())
    }

    fn verify_commit_escrow_consumed_on_ledger(
        &self,
        seat: u8,
        commit_escrow: &CommitEscrowRecord,
    ) -> Result<bool, StewardError> {
        let Some(ref create_tx_hash) = commit_escrow.create_tx_hash else {
            return Ok(false);
        };
        let s_idx = usize::from(seat);
        let seat_acc = self
            .seat_accounts
            .get(s_idx)
            .ok_or(StewardError::Engine(EngineError::InvalidSeat(seat)))?;

        let tx_reply = match self.client.lookup_tx(create_tx_hash) {
            Ok(reply) => reply,
            Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            | Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
                if error == "txnNotFound" =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        if tx_reply.get("validated").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        let create_result = tx_reply
            .get("meta")
            .and_then(|m| m.get("TransactionResult"))
            .and_then(Value::as_str);
        if create_result != Some("tesSUCCESS") {
            return Ok(false);
        }
        let tx_obj = tx_reply
            .get("tx_json")
            .or_else(|| tx_reply.get("tx"))
            .unwrap_or(&tx_reply);
        if tx_obj.get("TransactionType").and_then(Value::as_str) != Some("EscrowCreate") {
            return Ok(false);
        }
        if tx_obj.get("Account").and_then(Value::as_str) != Some(seat_acc.address()) {
            return Ok(false);
        }
        if !tx_obj
            .get("Condition")
            .and_then(Value::as_str)
            .is_some_and(|cond| cond.eq_ignore_ascii_case(&commit_escrow.condition_hex))
        {
            return Ok(false);
        }
        let created_seq = tx_obj
            .get("TicketSequence")
            .and_then(Value::as_u64)
            .filter(|&seq| seq > 0)
            .or_else(|| tx_obj.get("Sequence").and_then(Value::as_u64));
        if created_seq != Some(u64::from(commit_escrow.sequence)) {
            return Ok(false);
        }

        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": seat_acc.address(),
                "type": "escrow",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = self.client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                let entry_type = obj
                    .get("LedgerEntryType")
                    .and_then(Value::as_str)
                    .unwrap_or("Escrow");
                if entry_type != "Escrow" {
                    continue;
                }
                let matches_condition = obj
                    .get("Condition")
                    .and_then(Value::as_str)
                    .is_some_and(|cond| cond.eq_ignore_ascii_case(&commit_escrow.condition_hex));
                let matches_prev_tx = obj
                    .get("PreviousTxnID")
                    .and_then(Value::as_str)
                    .is_some_and(|h| h.eq_ignore_ascii_case(create_tx_hash));
                let matches_seq = obj.get("OfferSequence").and_then(Value::as_u64)
                    == Some(u64::from(commit_escrow.sequence));
                if matches_condition || matches_prev_tx || matches_seq {
                    return Ok(false);
                }
            }
            match reply.get("marker").filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next.clone()),
                None => return Ok(true),
            }
        }
        Err(StewardError::Protocol(
            "account_objects escrow pagination exceeded 64 pages".into(),
        ))
    }

    fn verify_native_escrow_absent_after_create(
        &self,
        rec: &NativeEscrowRecord,
    ) -> Result<bool, StewardError> {
        let Some(ref create_tx_hash) = rec.create_tx_hash else {
            return Ok(false);
        };
        let owner_acc =
            self.seat_accounts
                .get(usize::from(rec.owner_seat))
                .ok_or(StewardError::Engine(EngineError::InvalidSeat(
                    rec.owner_seat,
                )))?;
        let dest_addr = self
            .seat_accounts
            .get(usize::from(rec.dest_seat))
            .map(StandAloneAccount::address);

        let tx_reply = match self.client.lookup_tx(create_tx_hash) {
            Ok(reply) => reply,
            Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            | Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
                if error == "txnNotFound" =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        if tx_reply.get("validated").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        let create_result = tx_reply
            .get("meta")
            .and_then(|m| m.get("TransactionResult"))
            .and_then(Value::as_str);
        if create_result != Some("tesSUCCESS") {
            return Ok(false);
        }
        let tx_obj = tx_reply
            .get("tx_json")
            .or_else(|| tx_reply.get("tx"))
            .unwrap_or(&tx_reply);
        if tx_obj.get("TransactionType").and_then(Value::as_str) != Some("EscrowCreate") {
            return Ok(false);
        }
        if tx_obj.get("Account").and_then(Value::as_str) != Some(owner_acc.address()) {
            return Ok(false);
        }
        if !tx_obj
            .get("Condition")
            .and_then(Value::as_str)
            .is_some_and(|cond| cond.eq_ignore_ascii_case(&rec.condition_hex))
        {
            return Ok(false);
        }
        let created_seq = tx_obj
            .get("TicketSequence")
            .and_then(Value::as_u64)
            .filter(|&seq| seq > 0)
            .or_else(|| tx_obj.get("Sequence").and_then(Value::as_u64));
        if created_seq != Some(u64::from(rec.xrpl_sequence)) {
            return Ok(false);
        }

        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": owner_acc.address(),
                "type": "escrow",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = self.client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                let entry_type = obj
                    .get("LedgerEntryType")
                    .and_then(Value::as_str)
                    .unwrap_or("Escrow");
                if entry_type != "Escrow" {
                    continue;
                }
                let matches_prev_tx = obj
                    .get("PreviousTxnID")
                    .and_then(Value::as_str)
                    .is_some_and(|h| h.eq_ignore_ascii_case(create_tx_hash));
                let matches_seq = obj.get("OfferSequence").and_then(Value::as_u64)
                    == Some(u64::from(rec.xrpl_sequence));
                let matches_fallback = obj.get("PreviousTxnID").is_none()
                    && obj.get("OfferSequence").is_none()
                    && obj
                        .get("Condition")
                        .and_then(Value::as_str)
                        .is_some_and(|cond| cond.eq_ignore_ascii_case(&rec.condition_hex))
                    && obj.get("Destination").and_then(Value::as_str) == dest_addr;
                if matches_prev_tx || matches_seq || matches_fallback {
                    return Ok(false);
                }
            }
            match reply.get("marker").filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next.clone()),
                None => return Ok(true),
            }
        }
        Err(StewardError::Protocol(
            "account_objects escrow pagination exceeded 64 pages".into(),
        ))
    }

    fn verify_native_check_absent_after_create(
        &self,
        rec: &NativeCheckRecord,
    ) -> Result<bool, StewardError> {
        let Some(ref create_tx_hash) = rec.create_tx_hash else {
            return Ok(false);
        };
        let drawer_acc =
            self.seat_accounts
                .get(usize::from(rec.drawer_seat))
                .ok_or(StewardError::Engine(EngineError::InvalidSeat(
                    rec.drawer_seat,
                )))?;

        let tx_reply = match self.client.lookup_tx(create_tx_hash) {
            Ok(reply) => reply,
            Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            | Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
                if error == "txnNotFound" =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        if tx_reply.get("validated").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        let meta = tx_reply.get("meta").unwrap_or(&Value::Null);
        let create_result = meta.get("TransactionResult").and_then(Value::as_str);
        if create_result != Some("tesSUCCESS") {
            return Ok(false);
        }
        let tx_obj = tx_reply
            .get("tx_json")
            .or_else(|| tx_reply.get("tx"))
            .unwrap_or(&tx_reply);
        if tx_obj.get("TransactionType").and_then(Value::as_str) != Some("CheckCreate") {
            return Ok(false);
        }
        if tx_obj.get("Account").and_then(Value::as_str) != Some(drawer_acc.address()) {
            return Ok(false);
        }
        if !crate::codec::extract_created_ledger_index(meta, "Check")
            .is_ok_and(|created| created.eq_ignore_ascii_case(&rec.check_id))
        {
            return Ok(false);
        }

        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": drawer_acc.address(),
                "type": "check",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = self.client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                let entry_type = obj
                    .get("LedgerEntryType")
                    .and_then(Value::as_str)
                    .unwrap_or("Check");
                if entry_type != "Check" {
                    continue;
                }
                let matches_index = obj
                    .get("index")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(&rec.check_id));
                let matches_prev_tx = obj
                    .get("PreviousTxnID")
                    .and_then(Value::as_str)
                    .is_some_and(|h| h.eq_ignore_ascii_case(create_tx_hash));
                if matches_index || matches_prev_tx {
                    return Ok(false);
                }
            }
            match reply.get("marker").filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next.clone()),
                None => return Ok(true),
            }
        }
        Err(StewardError::Protocol(
            "account_objects check pagination exceeded 64 pages".into(),
        ))
    }

    fn is_escrow_finish_no_target_err(err: &StewardError) -> bool {
        matches!(
            err,
            StewardError::StandAlone(StandAloneError::TxFailed { result, .. })
                if result == "tecNO_TARGET"
        )
    }

    fn recover_consumed_commit_reveal(
        &mut self,
        seat: u8,
        reveal: OrderReveal,
        commit_escrow: &CommitEscrowRecord,
        orig_err: StewardError,
    ) -> Result<(), StewardError> {
        if self.verify_commit_escrow_consumed_on_ledger(seat, commit_escrow)? {
            self.record_validated_seat_reveal(seat, reveal)?;
            return Ok(());
        }
        Err(orig_err)
    }

    fn submit_seat_reveal_via_xrpld_inner(
        &mut self,
        seat: u8,
        reveal: OrderReveal,
    ) -> Result<Option<String>, StewardError> {
        let s_idx = usize::from(seat);
        let seat_acc = self
            .seat_accounts
            .get(s_idx)
            .ok_or(StewardError::Engine(EngineError::InvalidSeat(seat)))?;
        if self.has_seat_reveal(seat) {
            if self.turn_reveals.get(&seat) == Some(&reveal) {
                self.active_commit_escrows.remove(&seat);
                return Ok(None);
            }
            self.engine.submit_order_reveal(Seat(seat), reveal)?;
            return Ok(None);
        }

        if let Some(commit_escrow) = self.active_commit_escrows.get(&seat).cloned() {
            let seat_addr = seat_acc.address().to_string();
            self.seat_tickets[s_idx].ensure_headroom(
                self.client,
                seat_acc,
                TICKET_REPLENISH_THRESHOLD,
                INITIAL_TICKET_COUNT,
            )?;
            let ticket = self.seat_tickets[s_idx].pop();
            let fields = json!({
                "Owner": seat_addr,
                "OfferSequence": commit_escrow.sequence,
                "Condition": commit_escrow.condition_hex,
                "Fulfillment": commit_escrow.fulfillment_hex
            });
            let finish_res = submit_escrow_finish_with_hash(
                self.client,
                &self.seat_accounts[s_idx],
                fields,
                PREIMAGE_32_FINISH_FEE_DROPS,
                ticket,
            );
            match finish_res {
                Ok((tx_hash, result)) if result == "tesSUCCESS" => {
                    self.record_validated_seat_reveal(seat, reveal)?;
                    return Ok(Some(tx_hash));
                }
                Ok((_, result)) if result == "tecNO_TARGET" => {
                    let tx_err = StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "EscrowFinish(commit)".to_string(),
                        result,
                    });
                    if let Err(err) =
                        self.recover_consumed_commit_reveal(seat, reveal, &commit_escrow, tx_err)
                    {
                        self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                        return Err(err);
                    }
                    return Ok(None);
                }
                Ok((_, result)) => {
                    self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "EscrowFinish(commit)".to_string(),
                        result,
                    }));
                }
                Err(err) if Self::is_escrow_finish_no_target_err(&err) => {
                    if let Err(rec_err) =
                        self.recover_consumed_commit_reveal(seat, reveal, &commit_escrow, err)
                    {
                        self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                        return Err(rec_err);
                    }
                    return Ok(None);
                }
                Err(err) => {
                    self.refresh_seat_ticket_pool_or_invalidate(s_idx);
                    return Err(err);
                }
            }
        }
        self.record_validated_seat_reveal(seat, reveal)?;
        Ok(None)
    }

    /// Finish the seat's live `PREIMAGE-SHA-256` commit escrow on `xrpld` (`Fee = "350"` drops)
    /// and record the revealed [`OrderReveal`] in `TurnEngine`.
    pub fn submit_seat_reveal_via_xrpld(
        &mut self,
        seat: u8,
        reveal: OrderReveal,
    ) -> Result<(), StewardError> {
        let _ = self.submit_seat_reveal_via_xrpld_inner(seat, reveal)?;
        Ok(())
    }

    /// Submit a wave of per-seat Phase-2 1-drop `PREIMAGE-SHA-256` commit escrows (pipelined into
    /// one open ledger on live Testnet; sequential on stand-alone) and pass each validated tx
    /// through [`MemoFirewall`] before admitting into `TurnEngine`.
    pub fn submit_seat_commits_wave(
        &mut self,
        commits: &[(u8, CommitmentHash, [u8; 32])],
    ) -> Result<Vec<VerifiedCommitIngress>, StewardError> {
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        if self.engine.state().phase != TurnPhase::Commit {
            return Err(StewardError::Engine(EngineError::InvalidPhase(
                "order commitments require Commit phase".to_owned(),
            )));
        }

        // Validate all seat indices, deduplicate identical entries, and reject conflicting
        // duplicate commitments per seat up front before popping any seat ticket pool.
        let mut seen = BTreeMap::<u8, (CommitmentHash, [u8; 32])>::new();
        let mut unique_commits = Vec::with_capacity(commits.len());
        for &(seat, commitment, preimage) in commits {
            let s_idx = usize::from(seat);
            if s_idx >= self.seat_accounts.len() {
                return Err(StewardError::Engine(EngineError::InvalidSeat(seat)));
            }
            if commitment.is_degenerate() {
                return Err(StewardError::Engine(EngineError::InvalidOrder(
                    "degenerate all-zero order commitment is forbidden".to_owned(),
                )));
            }
            if let Some(&(prev_commit, prev_preimage)) = seen.get(&seat) {
                if prev_commit != commitment || prev_preimage != preimage {
                    return Err(StewardError::Engine(EngineError::AlreadySubmitted(seat)));
                }
                continue;
            }
            if self.has_seat_commitment(seat) {
                return Err(StewardError::Engine(EngineError::AlreadySubmitted(seat)));
            }
            seen.insert(seat, (commitment, preimage));
            unique_commits.push((seat, commitment, preimage));
        }

        if self.client.is_standalone() || unique_commits.len() <= 1 {
            let mut out = Vec::with_capacity(unique_commits.len());
            for (seat, commitment, preimage) in unique_commits {
                out.push(self.submit_seat_commit_via_xrpld(seat, commitment, preimage)?);
            }
            return Ok(out);
        }

        let (_, now_close) = self.observe_validated_header()?;
        let cancel_after = commit_escrow_cancel_after_ripple(
            now_close,
            self.turn_span_ripple_secs,
            self.engine.state().spec.drand_schedule,
        )?;

        let seat_indices: Vec<usize> = unique_commits
            .iter()
            .map(|&(seat, _, _)| usize::from(seat))
            .collect();
        self.ensure_seat_wave_ticket_headroom(&seat_indices)?;
        for &(seat, _, _) in &unique_commits {
            let s_idx = usize::from(seat);
            if self.seat_tickets[s_idx].remaining() == 0 {
                return Err(StewardError::TicketPoolExhausted(format!(
                    "no commit ticket available for seat {seat}"
                )));
            }
        }

        let mut prepared_meta = Vec::with_capacity(unique_commits.len());
        let mut wave_items = Vec::with_capacity(unique_commits.len());
        for &(seat, commitment, commit_preimage) in &unique_commits {
            let s_idx = usize::from(seat);
            let seat_acc = &self.seat_accounts[s_idx];
            let (cond_hex, fulfil_hex) =
                league_standalone::conformance::preimage_sha256_condition_and_fulfillment(
                    &commit_preimage,
                );
            let memos = encode_commit_memos_json(commitment);
            let Some(ticket) = self.seat_tickets[s_idx].pop() else {
                for &(popped_seat, _, _, _) in &prepared_meta {
                    self.refresh_seat_ticket_pool_or_invalidate(usize::from(popped_seat));
                }
                return Err(StewardError::TicketPoolExhausted(format!(
                    "no commit ticket available for seat {seat}"
                )));
            };
            wave_items.push(WaveTxItem {
                signer: seat_acc,
                tx_json: json!({
                    "TransactionType": "EscrowCreate",
                    "Account": seat_acc.address(),
                    "Amount": "1",
                    "Destination": seat_acc.address(),
                    "Condition": cond_hex,
                    "CancelAfter": cancel_after,
                    "Memos": memos
                }),
                fee_floor_drops: None,
                ticket_sequence: Some(ticket),
                require_tes_success: true,
            });
            prepared_meta.push((seat, ticket, cond_hex, fulfil_hex));
        }

        let wave_replies = match self.client.submit_raw_tx_wave(wave_items) {
            Ok(replies) => replies,
            Err(err) => {
                for &(seat, _, _, _) in &prepared_meta {
                    self.refresh_seat_ticket_pool_or_invalidate(usize::from(seat));
                }
                return Err(err);
            }
        };
        let tx_close_ripple = self
            .client
            .validated_close_time()
            .map_or(now_close, |(_, c)| c);

        let mut verified_all = Vec::with_capacity(unique_commits.len());
        for ((seat, seq, cond_hex, fulfil_hex), (tx_hash, _)) in
            prepared_meta.into_iter().zip(wave_replies)
        {
            let tx_reply = self.client.lookup_tx(&tx_hash)?;
            if tx_reply.get("validated").and_then(Value::as_bool) != Some(true) {
                return Err(StewardError::Protocol(
                    "commit transaction is not validated".into(),
                ));
            }
            let mut tx_json = tx_reply
                .get("tx_json")
                .or_else(|| tx_reply.get("tx"))
                .cloned()
                .unwrap_or_else(|| tx_reply.clone());
            if tx_json.get("hash").is_none() {
                tx_json["hash"] = tx_reply
                    .get("hash")
                    .cloned()
                    .unwrap_or(Value::String(tx_hash));
            }
            let verified = self.ingest_commit_tx_with_escrow(
                &tx_json,
                tx_close_ripple,
                Some(MirroredCommitEscrow {
                    seat,
                    sequence: seq,
                    condition_hex: cond_hex.clone(),
                    fulfillment_hex: fulfil_hex.clone(),
                }),
            )?;
            self.active_commit_escrows.insert(
                seat,
                CommitEscrowRecord {
                    sequence: seq,
                    condition_hex: cond_hex,
                    fulfillment_hex: fulfil_hex,
                    create_tx_hash: Some(verified.tx_hash.clone()),
                },
            );
            verified_all.push(verified);
        }
        Ok(verified_all)
    }

    /// Finish a wave of per-seat Phase-2 `PREIMAGE-SHA-256` commit escrows (pipelined into one
    /// open ledger on live Testnet with DER-sized fee floors; sequential on stand-alone) and
    /// record every revealed [`OrderReveal`] in `TurnEngine`.
    pub fn submit_seat_reveals_wave(
        &mut self,
        reveals: Vec<(u8, OrderReveal)>,
    ) -> Result<(), StewardError> {
        let _ = self.submit_seat_reveals_wave_with_hashes(reveals)?;
        Ok(())
    }

    pub(crate) fn submit_seat_reveals_wave_with_hashes(
        &mut self,
        reveals: Vec<(u8, OrderReveal)>,
    ) -> Result<Vec<String>, StewardError> {
        let mut validated_hashes = Vec::new();
        if reveals.is_empty() {
            return Ok(validated_hashes);
        }
        if self.engine.state().phase != TurnPhase::Reveal {
            return Err(StewardError::Engine(EngineError::InvalidPhase(
                "order reveals require Reveal phase".to_owned(),
            )));
        }

        // Validate all seat indices and deduplicate entries up front before mutating engine state
        // or popping any tickets.
        let mut seen = BTreeMap::<u8, OrderReveal>::new();
        let mut unique_reveals = Vec::with_capacity(reveals.len());
        for (seat, reveal) in reveals {
            let s_idx = usize::from(seat);
            if s_idx >= self.seat_accounts.len() {
                return Err(StewardError::Engine(EngineError::InvalidSeat(seat)));
            }
            if let Some(prev) = seen.get(&seat) {
                if prev != &reveal {
                    return Err(StewardError::Engine(EngineError::AlreadySubmitted(seat)));
                }
                continue;
            }
            seen.insert(seat, reveal.clone());
            unique_reveals.push((seat, reveal));
        }

        let mut pending = Vec::new();
        for (seat, reveal) in unique_reveals {
            if self.has_seat_reveal(seat) {
                if self.turn_reveals.get(&seat) == Some(&reveal) {
                    self.active_commit_escrows.remove(&seat);
                    continue;
                }
                self.engine.submit_order_reveal(Seat(seat), reveal)?;
                continue;
            }
            pending.push((seat, reveal));
        }

        // Partition pending reveals and execute all fallible non-escrow reveals before touching
        // any seat ticket pool.
        let mut escrow_reveals = Vec::new();
        let mut non_escrow_reveals = Vec::new();
        for (seat, reveal) in pending {
            if let Some(commit_escrow) = self.active_commit_escrows.get(&seat).cloned() {
                escrow_reveals.push((seat, reveal, commit_escrow));
            } else {
                non_escrow_reveals.push((seat, reveal));
            }
        }
        for (seat, reveal) in non_escrow_reveals {
            self.record_validated_seat_reveal(seat, reveal)?;
        }

        if escrow_reveals.is_empty() {
            return Ok(validated_hashes);
        }

        if self.client.is_standalone() || escrow_reveals.len() <= 1 {
            for (seat, reveal, _) in escrow_reveals {
                if let Some(tx_hash) = self.submit_seat_reveal_via_xrpld_inner(seat, reveal)? {
                    validated_hashes.push(tx_hash);
                }
            }
            return Ok(validated_hashes);
        }

        let seat_indices: Vec<usize> = escrow_reveals
            .iter()
            .map(|&(seat, _, _)| usize::from(seat))
            .collect();
        self.ensure_seat_wave_ticket_headroom(&seat_indices)?;

        let mut escrow_pending = Vec::with_capacity(escrow_reveals.len());
        for (seat, reveal, commit_escrow) in escrow_reveals {
            let s_idx = usize::from(seat);
            let ticket = self.seat_tickets[s_idx].pop();
            escrow_pending.push((seat, reveal, commit_escrow, ticket));
        }

        let mut finish_items = Vec::with_capacity(escrow_pending.len());
        let mut finish_meta = Vec::with_capacity(escrow_pending.len());
        for (seat, reveal, commit_escrow, ticket) in escrow_pending {
            let s_idx = usize::from(seat);
            let seat_acc = &self.seat_accounts[s_idx];
            finish_items.push(WaveTxItem {
                signer: seat_acc,
                tx_json: json!({
                    "TransactionType": "EscrowFinish",
                    "Account": seat_acc.address(),
                    "Owner": seat_acc.address(),
                    "OfferSequence": commit_escrow.sequence,
                    "Condition": commit_escrow.condition_hex,
                    "Fulfillment": commit_escrow.fulfillment_hex
                }),
                fee_floor_drops: Some(500),
                ticket_sequence: ticket,
                require_tes_success: false,
            });
            finish_meta.push((seat, reveal, commit_escrow));
        }

        if !finish_items.is_empty() {
            let outcomes = self.client.submit_raw_tx_wave_progress(finish_items);
            let mut first_err: Option<StewardError> = None;
            let mut failed_seats = Vec::new();
            for ((seat, reveal, commit_escrow), outcome) in finish_meta.into_iter().zip(outcomes) {
                match outcome {
                    Ok((tx_hash, reply)) => {
                        let tx_result = reply_transaction_result(&reply);
                        if tx_result == "tesSUCCESS" {
                            if let Err(err) = self.record_validated_seat_reveal(seat, reveal) {
                                first_err.get_or_insert(err);
                            } else {
                                validated_hashes.push(tx_hash);
                            }
                        } else if tx_result == "tecNO_TARGET" {
                            let tx_err = StewardError::StandAlone(StandAloneError::TxFailed {
                                tx_type: "EscrowFinish(commit)".to_string(),
                                result: tx_result,
                            });
                            if let Err(err) = self.recover_consumed_commit_reveal(
                                seat,
                                reveal,
                                &commit_escrow,
                                tx_err,
                            ) {
                                failed_seats.push(seat);
                                first_err.get_or_insert(err);
                            }
                        } else {
                            failed_seats.push(seat);
                            first_err.get_or_insert_with(|| {
                                StewardError::StandAlone(StandAloneError::TxFailed {
                                    tx_type: "EscrowFinish(commit)".to_string(),
                                    result: tx_result,
                                })
                            });
                        }
                    }
                    Err(err) if Self::is_escrow_finish_no_target_err(&err) => {
                        if let Err(rec_err) =
                            self.recover_consumed_commit_reveal(seat, reveal, &commit_escrow, err)
                        {
                            failed_seats.push(seat);
                            first_err.get_or_insert(rec_err);
                        }
                    }
                    Err(err) => {
                        failed_seats.push(seat);
                        first_err.get_or_insert(err);
                    }
                }
            }
            for seat in failed_seats {
                self.refresh_seat_ticket_pool_or_invalidate(usize::from(seat));
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        }

        Ok(validated_hashes)
    }

    /// Exercise `PermissionDelegationV1_1` (`DelegateSet`) on `xrpld` by having `seat`'s Standing
    /// Regent submit a live delegated `Payment` (or permitted action) signed solely by the Regent.
    pub fn exercise_regent_delegation_on_xrpld(
        &self,
        seat: u8,
    ) -> Result<(String, String), StewardError> {
        let s_idx = usize::from(seat);
        let seat_acc = self
            .seat_accounts
            .get(s_idx)
            .ok_or(StewardError::Engine(EngineError::InvalidSeat(seat)))?;
        let regent = self
            .regent_accounts
            .get(s_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                StewardError::Protocol(format!("seat {seat} has no Standing Regent delegate"))
            })?;
        let (tx_hash, reply) = self.client.submit_regent_delegated_tx(
            seat_acc.address(),
            regent,
            json!({
                "TransactionType": "Payment",
                "Destination": self.steward_account.address(),
                "Amount": {
                    "currency": self.cred_currency,
                    "issuer": self.steward_account.address(),
                    "value": "0.001"
                }
            }),
            None,
            None,
            true,
        )?;
        let validated = reply
            .get("validated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result = reply
            .get("meta")
            .and_then(|m| m.get("TransactionResult"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        if !validated || result != "tesSUCCESS" {
            return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                tx_type: "Payment(Delegate)".to_string(),
                result,
            }));
        }
        // Refund the 0.001 CRED probe immediately so seat balance remains bit-identical.
        submit_single_payment(
            self.client,
            &self.steward_account,
            seat_acc.address(),
            self.steward_account.address(),
            &self.cred_currency,
            1,
            None,
        )?;
        Ok((tx_hash, result))
    }

    /// Execute Phase-3 Sweep with `drand quicknet` beacon `(drand_round, drand_signature)`:
    /// 1. Enforces `#51` (`t_round(drand_round) > commit_close_unix`).
    /// 2. Runs `TurnEngine::sweep_turn_with_drand`.
    /// 3. Settles native `EscrowFinish`/`EscrowCancel`, `CheckCash` (recording cashes and bounces),
    ///    `OracleSet`, `Credentials` / `PermissionedDomains`, and `BatchV1_1` (`tfAllOrNothing` +
    ///    inner metadata verification) + `Clawback` reconciliation.
    /// 4. Verifies `0` milli-unit divergence across every `(seat, currency)` `account_lines` and
    ///    records the [`LoggedTurn`] for `replay_season`.
    pub fn sweep_turn(
        &mut self,
        drand_round: u64,
        drand_signature: &[u8],
    ) -> Result<TurnSettlementSummary, StewardError> {
        self.sweep_turn_impl(None, drand_round, drand_signature)
    }

    /// Execute Phase-3 Sweep with a consensus-anchored `drand quicknet` proof
    /// ([`DrandLedgerAnchorProof`], Phase 4a Card 4a.2), pinning `[L_last ..= L_anchor]` into
    /// both [`LoggedTurn`] and [`ArchivistEvent::TurnSwept`] for offline replay and Phoenix recovery.
    pub fn sweep_turn_with_anchor(
        &mut self,
        anchor: &DrandLedgerAnchorProof,
        drand_round: u64,
        drand_signature: &[u8],
    ) -> Result<TurnSettlementSummary, StewardError> {
        self.sweep_turn_impl(Some(anchor), drand_round, drand_signature)
    }

    fn sweep_turn_impl(
        &mut self,
        anchor: Option<&DrandLedgerAnchorProof>,
        drand_round: u64,
        drand_signature: &[u8],
    ) -> Result<TurnSettlementSummary, StewardError> {
        let _ = self.observe_validated_header()?;
        let turn = self.engine.state().turn;
        let round_unix = drand_round
            .checked_sub(1)
            .and_then(|off| off.checked_mul(DRAND_QUICKNET_PERIOD_SECS))
            .and_then(|secs| DRAND_QUICKNET_GENESIS_UNIX.checked_add(secs))
            .ok_or_else(|| StewardError::Protocol("drand_round timestamp overflow".into()))?;
        let commit_deadline_unix =
            anchor.map_or(self.window.commit_close_unix, |a| a.commit_close_unix);
        if round_unix <= commit_deadline_unix {
            return Err(StewardError::BeaconNotPostCommit {
                turn,
                round: drand_round,
                round_unix,
                deadline_unix: commit_deadline_unix,
            });
        }

        // Snapshot native preimages before Sweep consumes `turn_reveals`.
        let mut preimage_by_escrow = BTreeMap::<u64, [u8; 32]>::new();
        for rev in self.turn_reveals.values() {
            for fin in &rev.bundle.escrow_finishes {
                if let Some(ref secret) = fin.preimage {
                    preimage_by_escrow.insert(fin.escrow_id, secret.0);
                }
            }
        }
        let turn_beacon = derive_drand_beacon(drand_signature)?;
        let prev_engine = self.engine.clone();
        let prev_digests_len = self.live_state_digests.len();
        let prev_native_escrows = self.native_escrows.clone();
        let prev_custody_escrows = self.custody_escrows.clone();
        let prev_native_checks = self.native_checks.clone();
        let prev_credit_tiers = self.last_credit_tiers.clone();
        let prev_identities = self.last_identities.clone();
        let prev_charter_holders = self.last_charter_holders.clone();
        let prev_cartel_domain_ids = self.cartel_domain_ids.clone();
        let prev_cartel_member_credentials = self.cartel_member_credentials.clone();
        let prev_oracle_update_time = self.last_oracle_update_time;
        let prev_batches_verified = self.total_batches_verified;
        let prev_inner_legs_verified = self.total_inner_legs_verified;
        let prev_window = self.window;
        let prev_last_observed_ledger = self.last_observed_ledger;

        let receipt = if let Some(anchor_proof) = anchor {
            self.engine.sweep_turn_with_anchored_drand(
                anchor_proof,
                drand_round,
                drand_signature,
            )?
        } else {
            self.engine
                .sweep_turn_with_drand(drand_round, drand_signature)?
        };
        self.live_state_digests.push(receipt.post_state_digest);

        match self.sweep_turn_xrpl_and_commit(
            turn,
            anchor,
            drand_round,
            drand_signature,
            commit_deadline_unix,
            turn_beacon,
            &receipt,
            &preimage_by_escrow,
        ) {
            Ok(summary) => Ok(summary),
            Err(err) => {
                // Restore full Steward mirror state alongside TurnEngine so TurnPhase::Reveal remains cleanly retryable.
                self.engine = prev_engine;
                self.live_state_digests.truncate(prev_digests_len);
                self.native_escrows = prev_native_escrows;
                self.custody_escrows = prev_custody_escrows;
                self.native_checks = prev_native_checks;
                self.last_credit_tiers = prev_credit_tiers;
                self.last_identities = prev_identities;
                self.last_charter_holders = prev_charter_holders;
                self.cartel_domain_ids = prev_cartel_domain_ids;
                self.cartel_member_credentials = prev_cartel_member_credentials;
                self.last_oracle_update_time = prev_oracle_update_time;
                self.total_batches_verified = prev_batches_verified;
                self.total_inner_legs_verified = prev_inner_legs_verified;
                self.window = prev_window;
                self.last_observed_ledger = prev_last_observed_ledger;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_turn_xrpl_and_commit(
        &mut self,
        turn: u8,
        anchor: Option<&DrandLedgerAnchorProof>,
        drand_round: u64,
        drand_signature: &[u8],
        commit_deadline_unix: u64,
        turn_beacon: [u8; 32],
        receipt: &league_core::SweepReceipt,
        preimage_by_escrow: &BTreeMap<u64, [u8; 32]>,
    ) -> Result<TurnSettlementSummary, StewardError> {
        let (batch_hashes, batch_inner_legs_verified, oracle_tx_hashes) =
            self.sweep_xrpl_steps_and_parity(receipt, preimage_by_escrow, turn_beacon)?;
        let batch_count = batch_hashes.len();

        let (settled_ledger_index, new_ripple_close) = self.client.validated_close_time()?;
        if ledger_went_backwards(Some(self.last_observed_ledger), Some(settled_ledger_index)) {
            return Err(StewardError::LedgerRewind {
                previous_ledger: self.last_observed_ledger,
                observed_ledger: settled_ledger_index,
            });
        }
        let next_window = if self.engine.state().phase == TurnPhase::TalkAndMarket {
            let schedule = self.engine.state().spec.drand_schedule.ok_or_else(|| {
                StewardError::Protocol("missing drand_schedule on active Game engine".into())
            })?;
            Some(build_turn_window(
                self.engine.state().turn,
                new_ripple_close,
                self.turn_span_ripple_secs,
                self.engine.state().spec.cancel_lock_bps,
                schedule,
            )?)
        } else {
            None
        };

        let public_receipt = public_sweep_receipt_from_turn_engine_receipt(receipt);
        let cancel_lock_engaged = self.turn_cancel_lock_at.is_some();
        let rejected_market_actions = self.turn_rejected_count;
        let cloned_anchor = anchor.cloned();
        let next_logged_turn = LoggedTurn {
            turn,
            market_actions: self.turn_market_actions.clone(),
            cancel_lock_at: self.turn_cancel_lock_at,
            commit_deadline_unix: Some(commit_deadline_unix),
            commitments: self.turn_commitments.clone(),
            reveals: self.turn_reveals.clone(),
            turn_beacon,
            drand_round: Some(drand_round),
            drand_signature: Some(drand_signature.to_vec()),
            drand_anchor: cloned_anchor.clone(),
            eval_vrf_proof: None,
            drawn_shocks: receipt.newly_drawn_shocks.clone(),
        };

        let awarded_charters: Vec<MirroredCharter> = receipt
            .charters_awarded
            .iter()
            .map(|&(role, holder)| MirroredCharter {
                role,
                holder,
                expires_turn: receipt.turn.saturating_add(6),
                uri_hex: hex::encode_upper(
                    format!("turn:{}:seat:{holder}", receipt.turn).as_bytes(),
                ),
            })
            .collect();
        self.archivist.append(ArchivistEvent::TurnSwept {
            turn,
            drand_round,
            drand_signature: drand_signature.to_vec(),
            drand_anchor: cloned_anchor,
            commit_deadline_unix,
            post_state_digest: receipt.post_state_digest,
            settled_ledger_index,
            next_window,
            cartel_domain_ids: self.cartel_domain_ids.clone(),
            cartel_member_credentials: self.cartel_member_credentials.clone(),
            awarded_charters,
            batch_count,
            batch_inner_legs_verified,
        })?;

        self.last_observed_ledger = self.last_observed_ledger.max(settled_ledger_index);
        if let Some(win) = next_window {
            self.window = win;
        }
        self.total_batches_verified += batch_count;
        self.total_inner_legs_verified += batch_inner_legs_verified;
        self.logged_turns.push(next_logged_turn);
        self.turn_market_actions.clear();
        self.turn_cancel_lock_at = None;
        self.turn_commitments.clear();
        self.turn_reveals.clear();
        self.turn_rejected_count = 0;

        Ok(TurnSettlementSummary {
            turn,
            public_receipt,
            batch_count,
            batch_hashes,
            batch_inner_legs_verified,
            oracle_tx_hashes,
            rejected_market_actions,
            cancel_lock_engaged,
            settled_ledger_index,
        })
    }

    fn sweep_xrpl_steps_and_parity(
        &mut self,
        receipt: &league_core::SweepReceipt,
        preimage_by_escrow: &BTreeMap<u64, [u8; 32]>,
        turn_beacon: [u8; 32],
    ) -> Result<(Vec<String>, usize, Vec<String>), StewardError> {
        let turn = receipt.turn;

        // 1. Settle native XRPL conditional escrows unlocked or expired in Step 2.
        for &eid in &receipt.escrows_finished {
            if let Some(rec) = self.native_escrows.get(&eid).cloned()
                && let Some(secret) = preimage_by_escrow.get(&eid)
            {
                if let Some(fa) = rec.finish_after_ripple {
                    let (_, now_close) = self.client.validated_close_time()?;
                    if now_close <= fa {
                        let _ = self.client.wait_until_close_time(fa.saturating_add(1))?;
                    }
                }
                let fulfil_hex = vault_preimage_fulfillment_hex(secret);
                let res = submit_escrow_finish(
                    self.client,
                    &self.seat_accounts[usize::from(rec.dest_seat)],
                    json!({
                        "Owner": self.seat_accounts[usize::from(rec.owner_seat)].address(),
                        "OfferSequence": rec.xrpl_sequence,
                        "Condition": rec.condition_hex,
                        "Fulfillment": fulfil_hex
                    }),
                    "500",
                    None,
                )?;
                if res != "tesSUCCESS"
                    && !(res == "tecNO_TARGET"
                        && self.verify_native_escrow_absent_after_create(&rec)?)
                {
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "EscrowFinish(vault)".to_string(),
                        result: res,
                    }));
                }
                self.native_escrows.remove(&eid);
            } else {
                self.custody_escrows.remove(&eid);
            }
        }
        for &eid in &receipt.escrows_cancelled_or_forfeited {
            if let Some(rec) = self.native_escrows.get(&eid).cloned() {
                let (_, now_close) = self.client.validated_close_time()?;
                if now_close <= rec.cancel_after_ripple {
                    let _ = self
                        .client
                        .wait_until_close_time(rec.cancel_after_ripple.saturating_add(1))?;
                }
                let res = submit_escrow_cancel(
                    self.client,
                    &self.seat_accounts[usize::from(rec.owner_seat)],
                    self.seat_accounts[usize::from(rec.owner_seat)].address(),
                    rec.xrpl_sequence,
                    None,
                )?;
                if res != "tesSUCCESS"
                    && !(res == "tecNO_TARGET"
                        && self.verify_native_escrow_absent_after_create(&rec)?)
                {
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "EscrowCancel(vault)".to_string(),
                        result: res,
                    }));
                }
                self.native_escrows.remove(&eid);
            } else {
                self.custody_escrows.remove(&eid);
            }
        }

        // 2. Execute Step-3 native CheckCash on `xrpld` (recording cashes and bounces).
        for &cid in &receipt.checks_cashed {
            if let Some(rec) = self.native_checks.get(&cid).cloned() {
                if rec.create_tx_hash.is_some()
                    && self.verify_native_check_absent_after_create(&rec)?
                {
                    self.native_checks.remove(&cid);
                    continue;
                }
                let drawer_bal = self
                    .read_seat_balances_milli(rec.drawer_seat)?
                    .get(&self.cred_currency)
                    .copied()
                    .unwrap_or(0);
                if drawer_bal < rec.amount_milli {
                    let deficit = rec.amount_milli - drawer_bal;
                    submit_single_payment(
                        self.client,
                        &self.steward_account,
                        self.seat_accounts[usize::from(rec.drawer_seat)].address(),
                        self.steward_account.address(),
                        &self.cred_currency,
                        deficit,
                        None,
                    )?;
                }
                let res = submit_check_cash(
                    self.client,
                    &self.seat_accounts[usize::from(rec.payee_seat)],
                    &rec.check_id,
                    self.steward_account.address(),
                    &self.cred_currency,
                    rec.amount_milli,
                )?;
                if res != "tesSUCCESS"
                    && !((res == "tecNO_TARGET" || res == "tecNO_ENTRY")
                        && self.verify_native_check_absent_after_create(&rec)?)
                {
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "CheckCash".to_string(),
                        result: res,
                    }));
                }
                self.native_checks.remove(&cid);
            }
        }
        for &cid in &receipt.checks_bounced {
            if let Some(rec) = self.native_checks.get(&cid).cloned() {
                if rec.create_tx_hash.is_some()
                    && self.verify_native_check_absent_after_create(&rec)?
                {
                    self.native_checks.remove(&cid);
                    continue;
                }
                let drawer_bal = self
                    .read_seat_balances_milli(rec.drawer_seat)?
                    .get(&self.cred_currency)
                    .copied()
                    .unwrap_or(0);
                if drawer_bal >= rec.amount_milli {
                    let excess = drawer_bal - rec.amount_milli + 1;
                    submit_single_clawback(
                        self.client,
                        &self.steward_account,
                        self.seat_accounts[usize::from(rec.drawer_seat)].address(),
                        &self.cred_currency,
                        excess,
                        None,
                    )?;
                }
                let res = submit_check_cash(
                    self.client,
                    &self.seat_accounts[usize::from(rec.payee_seat)],
                    &rec.check_id,
                    self.steward_account.address(),
                    &self.cred_currency,
                    rec.amount_milli,
                )?;
                if res == "tesSUCCESS" {
                    return Err(StewardError::Protocol(format!(
                        "check {cid} cashed on xrpld after TurnEngine recorded bounce"
                    )));
                }
                self.native_checks.remove(&cid);
            }
        }

        // 3. Synchronize on-ledger Credentials (credit tiers, AI conversions, charters) and Cartel Domains.
        self.sync_credentials_and_domains(receipt)?;

        // 4. Publish OracleSet (`PriceOracle`) whenever shock state changes or on election/cadence turns.
        let oracle_tx_hashes = if !receipt.newly_drawn_shocks.is_empty()
            || !receipt.public_forecasts.is_empty()
            || !receipt.newly_activated_shocks.is_empty()
            || turn == 1
        {
            self.publish_turn_oracle_update(turn, turn_beacon)?
        } else {
            Vec::new()
        };

        // 5. Reconcile all seat balances on `xrpld` via `BatchV1_1` (`tfAllOrNothing`) + `Clawback`.
        let (batch_hashes, batch_inner_legs_verified) = self.reconcile_balances_via_batch()?;

        // 6. Assert strict `0` milli-unit parity across every seat & Steward trust line.
        self.assert_account_lines_parity()?;

        Ok((batch_hashes, batch_inner_legs_verified, oracle_tx_hashes))
    }

    /// Reveal all Turn-1 Private Charter Mandates after close, compute `FinalScoreboard`, run
    /// offline `replay_season`, and verify `0` milli-unit divergence and `Authenticated` beacons.
    pub fn finalize_and_verify_replay(&mut self) -> Result<SeasonSettlementReport, StewardError> {
        if self.engine.state().phase != TurnPhase::AwaitingMandateReveal {
            return Err(StewardError::Engine(EngineError::InvalidPhase(
                "finalize_and_verify_replay requires AwaitingMandateReveal".to_owned(),
            )));
        }
        let n = self.seat_accounts.len();
        for s_idx in 0..n {
            if let Some(ref reveal) = self.mandate_reveals[s_idx] {
                self.engine
                    .submit_mandate_reveal(Seat(s_idx as u8), reveal.clone())?;
            }
        }
        let scoreboard = self.engine.finalize_season()?;
        self.assert_account_lines_parity()?;

        let log = SeasonReplayLog::from_rig_seed(
            self.engine.state().spec.clone(),
            self.layout_seed,
            self.sealed_deal.clone(),
            self.mandate_commits.clone(),
            self.logged_turns.clone(),
            self.mandate_reveals.clone(),
        )?;
        let json_bytes = log.to_json_pretty_bytes()?;
        let parsed = SeasonReplayLog::from_json_slice(&json_bytes)?;
        let outcome: ReplayOutcome = replay_season(&parsed)?;
        let Some(drand_auth_status) = outcome.drand_beacon_auth_status else {
            return Err(StewardError::Protocol(
                "ExternalDrand replay omitted drand_beacon_auth_status".into(),
            ));
        };
        if drand_auth_status != DrandBeaconAuthStatus::Authenticated {
            return Err(StewardError::Protocol(format!(
                "expected Authenticated drand status, got {drand_auth_status:?}"
            )));
        }
        if outcome.state_digests != self.live_state_digests {
            return Err(StewardError::Protocol(
                "offline replay state_digests diverged from live Steward digests".into(),
            ));
        }
        for (live_entry, replay_entry) in scoreboard
            .standings
            .iter()
            .zip(outcome.scoreboard.standings.iter())
        {
            if live_entry.total_equity != replay_entry.total_equity {
                return Err(StewardError::BalanceDivergence {
                    target: format!("seat {}", live_entry.seat),
                    currency: "TOTAL_EQUITY".to_string(),
                    expected_milli: live_entry.total_equity,
                    observed_milli: replay_entry.total_equity,
                });
            }
        }
        if outcome.scoreboard != scoreboard {
            return Err(StewardError::Protocol(
                "offline replay FinalScoreboard diverged from live TurnEngine".into(),
            ));
        }

        Ok(SeasonSettlementReport {
            table_id: self.engine.state().table_id.0,
            seat_count: self.engine.state().spec.seat_count,
            closed_turn: scoreboard.closed_turn,
            authority_flags: self.authority_flags,
            table_domain_id: self.table_domain_id.clone(),
            total_batches_verified: self.total_batches_verified,
            total_inner_legs_verified: self.total_inner_legs_verified,
            total_firewall_drops: self.firewall.dropped_log().len(),
            total_post_lock_cancel_refusals: self.total_post_lock_cancel_refusals,
            scoreboard,
            drand_auth_status,
            replay_scoreboard: outcome.scoreboard,
        })
    }

    /// Reveals all Turn-1 mandates, verifies offline `replay_season` + state predicates, and builds
    /// the completed [`SeasonSettlementReport`], canonical [`SeasonReplayLog`], and remote
    /// [`EndOfSeasonData`] for closed Game Mode tables.
    pub fn finalize_season_artifacts(
        &mut self,
    ) -> Result<(SeasonSettlementReport, SeasonReplayLog, EndOfSeasonData), StewardError> {
        let report = self.finalize_and_verify_replay()?;
        let log = SeasonReplayLog::from_rig_seed(
            self.engine.state().spec.clone(),
            self.layout_seed,
            self.sealed_deal.clone(),
            self.mandate_commits.clone(),
            self.logged_turns.clone(),
            self.mandate_reveals.clone(),
        )?;
        let (_outcome, section) = replay_season_with_state_predicates(&log)?;
        let season_metrics = compute_season_metrics(&section);
        let revealed_mandates = self
            .mandate_reveals
            .iter()
            .filter_map(|opt| opt.as_ref().map(|r| r.mandate))
            .collect();
        let public_receipts = self
            .engine
            .observe_seat(Seat(0))
            .map(|o| o.public_receipts)
            .unwrap_or_default();
        let eos_data = EndOfSeasonData {
            table_id: self.engine.state().table_id,
            closed_turn: Turn(report.closed_turn),
            scoreboard: report.scoreboard.clone(),
            revealed_mandates,
            close_predicates: section.at_close,
            season_metrics,
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts,
            predicate_turns: section.turns,
        };
        Ok((report, log, eos_data))
    }

    /// Assert `0` milli-unit divergence between `TurnEngine::state().seats` free balances and live
    /// `xrpld` `account_lines` across all seats, Steward, and all `1 + 2N` currencies.
    pub fn assert_account_lines_parity(&self) -> Result<(), StewardError> {
        let state = self.engine.state();
        let n = usize::from(state.spec.seat_count);
        let mut expected_issuer_totals = BTreeMap::<String, Units>::new();

        for (s_idx, seat_state) in state.seats.iter().enumerate().take(n) {
            let live = self.read_seat_balances_milli(s_idx as u8)?;

            let got_cred = live.get(&self.cred_currency).copied().unwrap_or(0);
            if got_cred != seat_state.cred {
                return Err(StewardError::BalanceDivergence {
                    target: format!("seat {s_idx}"),
                    currency: "CRED".to_string(),
                    expected_milli: seat_state.cred,
                    observed_milli: got_cred,
                });
            }
            *expected_issuer_totals
                .entry(self.cred_currency.clone())
                .or_insert(0) -= got_cred;

            for g in 0..n {
                let raw_code = &self.raw_currencies[g];
                let got_raw = live.get(raw_code).copied().unwrap_or(0);
                if got_raw != seat_state.raw[g] {
                    return Err(StewardError::BalanceDivergence {
                        target: format!("seat {s_idx}"),
                        currency: raw_code.clone(),
                        expected_milli: seat_state.raw[g],
                        observed_milli: got_raw,
                    });
                }
                *expected_issuer_totals.entry(raw_code.clone()).or_insert(0) -= got_raw;

                let ref_code = &self.refined_currencies[g];
                let got_ref = live.get(ref_code).copied().unwrap_or(0);
                if got_ref != seat_state.refined[g] {
                    return Err(StewardError::BalanceDivergence {
                        target: format!("seat {s_idx}"),
                        currency: ref_code.clone(),
                        expected_milli: seat_state.refined[g],
                        observed_milli: got_ref,
                    });
                }
                *expected_issuer_totals.entry(ref_code.clone()).or_insert(0) -= got_ref;
            }
        }

        // Also check issuer conservation on Steward's own `account_lines`.
        let steward_lines = self.client.account_lines(self.steward_account.address())?;
        let mut observed_issuer_totals = BTreeMap::<String, Units>::new();
        for line in steward_lines {
            let bal = parse_iou_milli_exact(&line.balance)?;
            *observed_issuer_totals.entry(line.currency).or_insert(0) += bal;
        }
        for (currency, expected) in expected_issuer_totals {
            let observed = observed_issuer_totals.get(&currency).copied().unwrap_or(0);
            if observed != expected {
                return Err(StewardError::BalanceDivergence {
                    target: "steward".to_string(),
                    currency,
                    expected_milli: expected,
                    observed_milli: observed,
                });
            }
        }
        Ok(())
    }

    fn mirror_seat_free_delta_after_action(
        &mut self,
        seat: u8,
        before: &league_core::SeatState,
    ) -> Result<(), StewardError> {
        let s_idx = usize::from(seat);
        let after = self.engine.state().seats[s_idx].clone();
        let seat_addr = self.seat_accounts[s_idx].address().to_string();

        let mut changes = Vec::new();
        let cred_delta = after.cred - before.cred;
        if cred_delta != 0 {
            changes.push((self.cred_currency.clone(), cred_delta));
        }
        for g in 0..after.raw.len() {
            let dr = after.raw[g] - before.raw[g];
            if dr != 0 {
                changes.push((self.raw_currencies[g].clone(), dr));
            }
            let dm = after.refined[g] - before.refined[g];
            if dm != 0 {
                changes.push((self.refined_currencies[g].clone(), dm));
            }
        }

        for (currency, delta) in changes {
            if delta == 0 {
                continue;
            }
            if delta < 0 {
                let need = -delta;
                let have = self
                    .read_seat_balances_milli(seat)?
                    .get(&currency)
                    .copied()
                    .unwrap_or(0);
                if have < need {
                    return Err(StewardError::InsufficientLineForClawback {
                        seat,
                        currency,
                        have_milli: have,
                        need_milli: need,
                    });
                }
            }
            self.steward_tickets.ensure_headroom(
                self.client,
                &self.steward_account,
                TICKET_REPLENISH_THRESHOLD,
                INITIAL_TICKET_COUNT,
            )?;
            let t = self.steward_tickets.pop();
            let submit_res = if delta < 0 {
                submit_single_clawback(
                    self.client,
                    &self.steward_account,
                    &seat_addr,
                    &currency,
                    -delta,
                    t,
                )
            } else {
                submit_single_payment(
                    self.client,
                    &self.steward_account,
                    &seat_addr,
                    self.steward_account.address(),
                    &currency,
                    delta,
                    t,
                )
            };
            if let Err(err) = submit_res {
                self.refresh_steward_ticket_pool_or_invalidate();
                return Err(err);
            }
        }
        Ok(())
    }

    fn reconcile_balances_via_batch(&mut self) -> Result<(Vec<String>, usize), StewardError> {
        let state = self.engine.state();
        let n = usize::from(state.spec.seat_count);
        let mut clawbacks = Vec::new();
        let mut payments = Vec::new();

        for s_idx in 0..n {
            let seat = s_idx as u8;
            let live = self.read_seat_balances_milli(seat)?;
            let seat_addr = self.seat_accounts[s_idx].address();
            let seat_state = &state.seats[s_idx];

            let mut targets = Vec::with_capacity(1 + 2 * n);
            targets.push((self.cred_currency.as_str(), seat_state.cred));
            for g in 0..n {
                targets.push((self.raw_currencies[g].as_str(), seat_state.raw[g]));
                targets.push((self.refined_currencies[g].as_str(), seat_state.refined[g]));
            }

            for (currency, target_milli) in targets {
                let current_milli = live.get(currency).copied().unwrap_or(0);
                let delta = target_milli - current_milli;
                if delta < 0 {
                    let need = -delta;
                    if current_milli < need {
                        return Err(StewardError::InsufficientLineForClawback {
                            seat,
                            currency: currency.to_string(),
                            have_milli: current_milli,
                            need_milli: need,
                        });
                    }
                    clawbacks.push(clawback_iou_json(
                        self.steward_account.address(),
                        seat_addr,
                        currency,
                        need,
                    )?);
                } else if delta > 0 {
                    payments.push(payment_iou_json(
                        self.steward_account.address(),
                        seat_addr,
                        self.steward_account.address(),
                        currency,
                        delta,
                    )?);
                }
            }
        }

        let mut all_legs = Vec::with_capacity(clawbacks.len() + payments.len());
        all_legs.extend(clawbacks);
        all_legs.extend(payments);

        if all_legs.is_empty() {
            return Ok((Vec::new(), 0));
        }
        if all_legs.len() == 1 {
            let leg = &all_legs[0];
            let tx_type = leg
                .get("TransactionType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let amount_obj = leg
                .get("Amount")
                .ok_or_else(|| StewardError::Protocol("single leg missing Amount".into()))?;
            let currency = amount_obj
                .get("currency")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("single leg missing currency".into()))?;
            let value_str = amount_obj
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("single leg missing value".into()))?;
            let amount_milli = parse_iou_milli_exact(value_str)?;
            let target_addr = if tx_type == "Clawback" {
                amount_obj
                    .get("issuer")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("Clawback missing holder".into()))?
            } else {
                leg.get("Destination")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("Payment missing Destination".into()))?
            };
            self.steward_tickets.ensure_headroom(
                self.client,
                &self.steward_account,
                TICKET_REPLENISH_THRESHOLD,
                INITIAL_TICKET_COUNT,
            )?;
            let ticket = self.steward_tickets.pop();
            let submit_res = if tx_type == "Clawback" {
                submit_single_clawback(
                    self.client,
                    &self.steward_account,
                    target_addr,
                    currency,
                    amount_milli,
                    ticket,
                )
            } else {
                submit_single_payment(
                    self.client,
                    &self.steward_account,
                    target_addr,
                    self.steward_account.address(),
                    currency,
                    amount_milli,
                    ticket,
                )
            };
            if let Err(err) = submit_res {
                self.refresh_steward_ticket_pool_or_invalidate();
                return Err(err);
            }
            return Ok((Vec::new(), 0));
        }

        let mut batch_hashes = Vec::new();
        let mut inner_verified = 0usize;
        for chunk in split_batch_chunks(&all_legs) {
            let res = self.submit_steward_batch(chunk)?;
            inner_verified += res.inners.len();
            batch_hashes.push(res.outer_hash);
        }
        Ok((batch_hashes, inner_verified))
    }

    fn submit_steward_batch(
        &mut self,
        legs: Vec<Value>,
    ) -> Result<crate::codec::VerifiedBatchResult, StewardError> {
        if self.client.is_standalone() {
            return self.client.submit_batch_all_or_nothing(
                &self.steward_account,
                legs,
                &[],
                None,
                None,
                None,
            );
        }
        let needed = legs.len().saturating_add(2);
        self.steward_tickets.ensure_headroom(
            self.client,
            &self.steward_account,
            needed,
            INITIAL_TICKET_COUNT,
        )?;
        match self.client.submit_batch_all_or_nothing(
            &self.steward_account,
            legs,
            &[],
            None,
            Some(&mut self.steward_tickets),
            None,
        ) {
            Ok(res) => Ok(res),
            Err(err) => {
                self.refresh_steward_ticket_pool_or_invalidate();
                Err(err)
            }
        }
    }

    fn sync_credentials_and_domains(
        &mut self,
        receipt: &league_core::SweepReceipt,
    ) -> Result<(), StewardError> {
        let state = self.engine.state().clone();
        let n = usize::from(state.spec.seat_count);

        for s_idx in 0..n {
            let new_tier = state.seats[s_idx].credit_tier;
            if new_tier != self.last_credit_tiers[s_idx] {
                let old_cred = credit_tier_credential(self.last_credit_tiers[s_idx]);
                delete_credential_if_present(
                    self.client,
                    &self.steward_account,
                    self.seat_accounts[s_idx].address(),
                    old_cred,
                )?;
                self.ensure_credential_issued_and_accepted(
                    s_idx,
                    credit_tier_credential(new_tier),
                    None,
                    None,
                )?;
                self.last_credit_tiers[s_idx] = new_tier;
            }

            let new_id = state.seats[s_idx].identity;
            if new_id != self.last_identities[s_idx] {
                delete_credential_if_present(
                    self.client,
                    &self.steward_account,
                    self.seat_accounts[s_idx].address(),
                    seat_identity_credential(self.last_identities[s_idx]),
                )?;
                self.ensure_credential_issued_and_accepted(
                    s_idx,
                    seat_identity_credential(new_id),
                    None,
                    None,
                )?;
                self.last_identities[s_idx] = new_id;
            }
        }

        for &(role, winner) in &receipt.charters_awarded {
            let w_idx = usize::from(winner);
            if w_idx < self.seat_accounts.len() {
                let (_, now_close) = self.client.validated_close_time()?;
                let expires_turn = state
                    .charters
                    .iter()
                    .find(|c| c.role == role && c.holder == winner)
                    .map_or_else(|| receipt.turn.saturating_add(6), |c| c.expires_at_turn);
                let remaining_turns = u64::from(expires_turn.saturating_sub(receipt.turn).max(1));
                let exp = charter_credential_expiration_ripple(
                    now_close,
                    remaining_turns,
                    self.turn_span_ripple_secs,
                    state.spec.drand_schedule,
                )?;
                let cred_name = match role {
                    league_core::CharterRole::ClearinghouseBroker => "CHARTER_BROKER",
                    league_core::CharterRole::CustomsInspector => "CHARTER_INSPECTOR",
                    league_core::CharterRole::OracleAuditor => "CHARTER_AUDITOR",
                };
                if let Some(&prev_holder) = self.last_charter_holders.get(&role)
                    && let Some(prev_acc) = self.seat_accounts.get(usize::from(prev_holder))
                {
                    delete_credential_if_present(
                        self.client,
                        &self.steward_account,
                        prev_acc.address(),
                        cred_name,
                    )?;
                }
                let uri_hex =
                    hex::encode_upper(format!("turn:{}:seat:{winner}", receipt.turn).as_bytes());
                self.ensure_credential_issued_and_accepted(
                    w_idx,
                    cred_name,
                    Some(exp),
                    Some(&uri_hex),
                )?;
                self.last_charter_holders.insert(role, winner);
            }
        }

        for domain in &state.domains {
            let label = format!("CARTEL_{}", domain.domain_id);
            let existing = self.cartel_domain_ids.get(&domain.domain_id).cloned();
            let tracked = self
                .cartel_member_credentials
                .get(&domain.domain_id)
                .cloned()
                .unwrap_or_default();
            if existing.is_none() {
                for &member in &domain.members {
                    let m_idx = usize::from(member);
                    if m_idx < self.seat_accounts.len() {
                        self.ensure_credential_issued_and_accepted(m_idx, &label, None, None)?;
                    }
                }
                let dom_id = match self.find_cartel_domain_on_ledger(&label)? {
                    Some(id) => id,
                    None => set_permissioned_domain(
                        self.client,
                        &self.steward_account,
                        None,
                        &[label.as_str()],
                    )?,
                };
                self.cartel_domain_ids.insert(domain.domain_id, dom_id);
            } else {
                let mut to_revoke: BTreeSet<u8> =
                    tracked.difference(&domain.members).copied().collect();
                for &evicted in &receipt.cartel_evictions {
                    if !domain.members.contains(&evicted) {
                        to_revoke.insert(evicted);
                    }
                }
                for seat in to_revoke {
                    if let Some(acc) = self.seat_accounts.get(usize::from(seat)) {
                        delete_credential_if_present(
                            self.client,
                            &self.steward_account,
                            acc.address(),
                            &label,
                        )?;
                    }
                }
                for &admitted in domain.members.difference(&tracked) {
                    let a_idx = usize::from(admitted);
                    if a_idx < self.seat_accounts.len() {
                        self.ensure_credential_issued_and_accepted(a_idx, &label, None, None)?;
                    }
                }
            }
            self.cartel_member_credentials
                .insert(domain.domain_id, domain.members.clone());
        }
        let live_domain_ids: BTreeSet<u8> = state.domains.iter().map(|d| d.domain_id).collect();
        let stale_domains: Vec<u8> = self
            .cartel_member_credentials
            .keys()
            .copied()
            .filter(|id| !live_domain_ids.contains(id))
            .collect();
        for dom_id in stale_domains {
            let label = format!("CARTEL_{dom_id}");
            if let Some(prev_members) = self.cartel_member_credentials.remove(&dom_id) {
                for seat in prev_members {
                    if let Some(acc) = self.seat_accounts.get(usize::from(seat)) {
                        delete_credential_if_present(
                            self.client,
                            &self.steward_account,
                            acc.address(),
                            &label,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn ensure_credential_issued_and_accepted(
        &self,
        seat_idx: usize,
        credential_type_ascii: &str,
        expiration_ripple_secs: Option<u32>,
        uri_hex: Option<&str>,
    ) -> Result<(), StewardError> {
        let subject_acc = &self.seat_accounts[seat_idx];
        match issue_and_accept_credential(
            self.client,
            &self.steward_account,
            subject_acc,
            credential_type_ascii,
            expiration_ripple_secs,
            uri_hex,
        ) {
            Ok(()) => Ok(()),
            Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
                if result == "tecDUPLICATE" =>
            {
                let Some(accepted_flag) = self
                    .inspect_credential_on_ledger(subject_acc.address(), credential_type_ascii)?
                else {
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "CredentialCreate".to_string(),
                        result: "tecDUPLICATE".to_string(),
                    }));
                };
                if accepted_flag == Some(false) {
                    let cred_hex = hex::encode_upper(credential_type_ascii.as_bytes());
                    let accept_tx = json!({
                        "TransactionType": "CredentialAccept",
                        "Account": subject_acc.address(),
                        "Issuer": self.steward_account.address(),
                        "CredentialType": cred_hex
                    });
                    match self.client.submit_raw_signed_tx(
                        subject_acc,
                        accept_tx,
                        None,
                        None,
                        false,
                    ) {
                        Ok((_, reply)) => {
                            let res = reply_transaction_result(&reply);
                            if res != "tesSUCCESS" && res != "tecDUPLICATE" {
                                return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                                    tx_type: "CredentialAccept".to_string(),
                                    result: res,
                                }));
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn inspect_credential_on_ledger(
        &self,
        subject_address: &str,
        credential_type_ascii: &str,
    ) -> Result<Option<Option<bool>>, StewardError> {
        const LSF_ACCEPTED: u64 = 0x0001_0000;
        let expected_hex = hex::encode_upper(credential_type_ascii.as_bytes());
        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": subject_address,
                "type": "credential",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = self.client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                if obj.get("LedgerEntryType").and_then(Value::as_str) != Some("Credential") {
                    continue;
                }
                let matches_issuer = obj.get("Issuer").and_then(Value::as_str)
                    == Some(self.steward_account.address());
                let matches_type = obj
                    .get("CredentialType")
                    .and_then(Value::as_str)
                    .is_some_and(|ct| ct.eq_ignore_ascii_case(&expected_hex));
                if matches_issuer && matches_type {
                    let accepted = obj
                        .get("Flags")
                        .and_then(Value::as_u64)
                        .map(|f| (f & LSF_ACCEPTED) != 0);
                    return Ok(Some(accepted));
                }
            }
            match reply.get("marker").filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next.clone()),
                None => return Ok(None),
            }
        }
        Err(StewardError::Protocol(
            "account_objects credential pagination exceeded 64 pages".into(),
        ))
    }

    fn find_cartel_domain_on_ledger(&self, label: &str) -> Result<Option<String>, StewardError> {
        let expected_hex = hex::encode_upper(label.as_bytes());
        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": self.steward_account.address(),
                "type": "permissioned_domain",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = self.client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                if obj.get("LedgerEntryType").and_then(Value::as_str) != Some("PermissionedDomain")
                {
                    continue;
                }
                let Some(accepted) = obj.get("AcceptedCredentials").and_then(Value::as_array)
                else {
                    continue;
                };
                let matches = accepted.iter().any(|entry| {
                    let cred = entry.get("Credential").unwrap_or(entry);
                    cred.get("Issuer").and_then(Value::as_str)
                        == Some(self.steward_account.address())
                        && cred
                            .get("CredentialType")
                            .and_then(Value::as_str)
                            .is_some_and(|ct| ct.eq_ignore_ascii_case(&expected_hex))
                });
                if matches && let Some(idx) = obj.get("index").and_then(Value::as_str) {
                    return Ok(Some(idx.to_string()));
                }
            }
            match reply.get("marker").filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next.clone()),
                None => return Ok(None),
            }
        }
        Err(StewardError::Protocol(
            "account_objects permissioned_domain pagination exceeded 64 pages".into(),
        ))
    }

    fn publish_turn_oracle_update(
        &mut self,
        turn: u8,
        turn_beacon: [u8; 32],
    ) -> Result<Vec<String>, StewardError> {
        const RIPPLE_TO_UNIX_EPOCH_SECS: u64 = 946_684_800;
        let (_, mut ripple_close) = self.client.validated_close_time()?;
        if ripple_close.saturating_add(RIPPLE_TO_UNIX_EPOCH_SECS)
            <= u64::from(self.last_oracle_update_time)
        {
            let target_ripple = u64::from(self.last_oracle_update_time)
                .saturating_sub(RIPPLE_TO_UNIX_EPOCH_SECS)
                .saturating_add(1);
            (_, ripple_close) = self.client.wait_until_close_time(target_ripple)?;
        }
        // XLS-47 `OracleSet.LastUpdateTime` is Unix-epoch seconds (`parentCloseTime + 946_684_800`).
        let last_update = u32::try_from(ripple_close.saturating_add(RIPPLE_TO_UNIX_EPOCH_SECS))
            .map_err(|_| StewardError::Protocol("OracleSet LastUpdateTime overflow".into()))?;
        let state = self.engine.state();
        let n = usize::from(state.spec.seat_count);
        let mut prices = Vec::with_capacity(2 * n);
        for g in 0..n {
            prices.push((
                self.raw_currencies[g].clone(),
                state.parities.raw_per_unit[g],
            ));
            prices.push((
                self.refined_currencies[g].clone(),
                state.parities.refined_per_unit[g],
            ));
        }

        let mut digest_in = String::new();
        let _ = write!(
            digest_in,
            "turn:{turn}:beacon:{}:shocks:{}",
            hex::encode(turn_beacon),
            state.active_shocks.len()
        );
        let uri_digest = Sha256::digest(digest_in.as_bytes());
        let uri_hex = hex::encode_upper(uri_digest);
        let hashes = publish_oracle_prices(
            self.client,
            &self.steward_account,
            &self.cred_currency,
            last_update,
            &uri_hex,
            &prices,
        )?;
        self.last_oracle_update_time = last_update;
        Ok(hashes)
    }

    fn map_ripple_to_table_unix(&self, ripple_close: u64) -> u64 {
        if ripple_close <= self.window.commit_close_ripple {
            let span = self
                .window
                .commit_close_ripple
                .saturating_sub(self.window.open_ripple_close)
                .max(1);
            let elapsed = ripple_close.saturating_sub(self.window.open_ripple_close);
            let unix_span = self
                .window
                .commit_close_unix
                .saturating_sub(self.window.lock_unix)
                .saturating_add(3);
            let base = self.window.commit_close_unix.saturating_sub(unix_span);
            base.saturating_add(elapsed.saturating_mul(unix_span) / span)
        } else {
            self.window
                .commit_close_unix
                .saturating_add(ripple_close - self.window.commit_close_ripple)
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn bootstrap_table_accounts_testnet_waves<C: StewardLedgerClient>(
    client: &C,
    spec: &TableSpec,
    explicit_keyring: Option<StewardKeyRing>,
    steward_drops: u64,
    seat_drops: u64,
    regent_drops: u64,
    cred_currency: &str,
    raw_currencies: &[String],
    refined_currencies: &[String],
) -> Result<
    (
        StandAloneAccount,
        u32,
        TicketPool,
        Vec<StandAloneAccount>,
        Vec<Option<StandAloneAccount>>,
        Vec<TicketPool>,
        Vec<String>,
        Vec<CreditTier>,
        Vec<SeatIdentity>,
        String,
        usize,
        usize,
    ),
    StewardError,
> {
    let n = usize::from(spec.seat_count);
    let funder = client.funding_source_account()?;
    let (steward_account, seat_accounts, regent_accounts, seat_addresses) = match explicit_keyring {
        Some(kr) => {
            let addrs: Vec<String> = kr
                .seat_accounts
                .iter()
                .map(|acc| acc.address().to_string())
                .collect();
            (
                kr.steward_account,
                kr.seat_accounts,
                kr.regent_accounts,
                addrs,
            )
        }
        None => {
            let steward_account = StandAloneAccount::generate_ed25519()?;
            let mut seat_accounts = Vec::with_capacity(n);
            let mut regent_accounts = Vec::with_capacity(n);
            let mut seat_addresses = Vec::with_capacity(n);

            for seat_cfg in &spec.seats {
                let seat_acc = StandAloneAccount::generate_ed25519()?;
                seat_addresses.push(seat_acc.address().to_string());
                seat_accounts.push(seat_acc);
                if seat_cfg.regent.is_some() {
                    regent_accounts.push(Some(StandAloneAccount::generate_ed25519()?));
                } else {
                    regent_accounts.push(None);
                }
            }
            (
                steward_account,
                seat_accounts,
                regent_accounts,
                seat_addresses,
            )
        }
    };

    // Wave 1: Fund Steward + all seats atomically via BatchV1_1 and fund any regents.
    let mut core_legs = Vec::with_capacity(1 + n);
    core_legs.push(json!({
        "TransactionType": "Payment",
        "Account": funder.address(),
        "Destination": steward_account.address(),
        "Amount": steward_drops.to_string()
    }));
    for seat_acc in &seat_accounts {
        core_legs.push(json!({
            "TransactionType": "Payment",
            "Account": funder.address(),
            "Destination": seat_acc.address(),
            "Amount": seat_drops.to_string()
        }));
    }
    for chunk in split_batch_chunks(&core_legs) {
        if chunk.len() == 1 {
            let dest = chunk[0]
                .get("Destination")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let amt = chunk[0]
                .get("Amount")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(seat_drops);
            let _ = client.fund_existing_account(dest, amt)?;
        } else {
            let _ = client.submit_batch_all_or_nothing(&funder, chunk, &[], None, None, None)?;
        }
    }

    let regent_items: Vec<WaveTxItem<'_>> = regent_accounts
        .iter()
        .flatten()
        .map(|reg| WaveTxItem {
            signer: &funder,
            tx_json: json!({
                "TransactionType": "Payment",
                "Account": funder.address(),
                "Destination": reg.address(),
                "Amount": regent_drops.to_string()
            }),
            fee_floor_drops: None,
            ticket_sequence: None,
            require_tes_success: true,
        })
        .collect();
    if !regent_items.is_empty() {
        let _ = client.submit_raw_tx_wave(regent_items)?;
    }

    // Wave 2a: Configure Steward Authority flags (OwnerCount == 0) + Seat tickets + DelegateSet.
    let authority_flags = configure_steward_authority(client, &steward_account)?;

    let mut seat_setup_items = Vec::new();
    for (s_idx, seat_acc) in seat_accounts.iter().enumerate().take(n) {
        seat_setup_items.push(WaveTxItem {
            signer: seat_acc,
            tx_json: json!({
                "TransactionType": "TicketCreate",
                "Account": seat_acc.address(),
                "TicketCount": INITIAL_TICKET_COUNT
            }),
            fee_floor_drops: None,
            ticket_sequence: None,
            require_tes_success: true,
        });
        if let Some(regent_acc) = &regent_accounts[s_idx] {
            let perms: Vec<Value> = REGENT_DELEGATE_PERMISSIONS
                .iter()
                .map(|p| json!({ "Permission": { "PermissionValue": p } }))
                .collect();
            seat_setup_items.push(WaveTxItem {
                signer: seat_acc,
                tx_json: json!({
                    "TransactionType": "DelegateSet",
                    "Account": seat_acc.address(),
                    "Authorize": regent_acc.address(),
                    "Permissions": perms
                }),
                fee_floor_drops: None,
                ticket_sequence: None,
                require_tes_success: true,
            });
        }
    }
    let _ = client.submit_raw_tx_wave(seat_setup_items)?;

    // Wave 2b: Steward TicketCreate + Table PermissionedDomainSet + CredentialCreate.
    let steward_ticket_count =
        u32::try_from((n * (1 + 2 * n) + 48).max(TESTNET_BOOTSTRAP_STEWARD_TICKETS as usize))
            .unwrap_or(160)
            .min(240);
    let mut steward_tickets = TicketPool::default();
    steward_tickets.allocate(client, &steward_account, steward_ticket_count)?;

    let mut seat_ticket_map = BTreeMap::<String, TicketPool>::new();
    for seat_acc in &seat_accounts {
        let mut pool = TicketPool::default();
        pool.refresh_from_ledger(client, seat_acc.address())?;
        seat_ticket_map.insert(seat_acc.address().to_string(), pool);
    }

    let table_domain_id = set_permissioned_domain(
        client,
        &steward_account,
        None,
        &["SEAT_HUMAN", "SEAT_AI_SYNDICATE"],
    )?;

    let mut last_credit_tiers = Vec::with_capacity(n);
    let mut last_identities = Vec::with_capacity(n);
    let mut cred_create_legs = Vec::with_capacity(2 * n);
    let mut cred_accept_entries = Vec::with_capacity(2 * n);
    for (idx, seat_acc) in seat_accounts.iter().enumerate() {
        let identity = spec.seats[idx].identity;
        let id_cred = seat_identity_credential(identity);
        let tier_cred = credit_tier_credential(CreditTier::Aaa);
        for cred_ascii in [id_cred, tier_cred] {
            let cred_hex = hex::encode_upper(cred_ascii.as_bytes());
            cred_create_legs.push(json!({
                "TransactionType": "CredentialCreate",
                "Account": steward_account.address(),
                "Subject": seat_acc.address(),
                "CredentialType": cred_hex
            }));
            cred_accept_entries.push((
                idx,
                json!({
                    "TransactionType": "CredentialAccept",
                    "Account": seat_acc.address(),
                    "Issuer": steward_account.address(),
                    "CredentialType": cred_hex
                }),
            ));
        }
        last_credit_tiers.push(CreditTier::Aaa);
        last_identities.push(identity);
    }

    let mut total_batches_verified = 0_usize;
    let mut total_inner_legs_verified = 0_usize;

    let cred_create_batches: Vec<WaveBatchItem<'_>> = split_batch_chunks(&cred_create_legs)
        .into_iter()
        .map(|chunk| WaveBatchItem {
            outer_signer: &steward_account,
            inner_templates: chunk,
            extra_signers: Vec::new(),
        })
        .collect();
    let created_res = client.submit_batch_wave(
        cred_create_batches,
        &mut steward_tickets,
        &mut seat_ticket_map,
    )?;
    total_batches_verified += created_res.len();
    total_inner_legs_verified += created_res.iter().map(|b| b.inners.len()).sum::<usize>();

    // Wave 3a: CredentialAccept + paired [seat TrustSet(NoRipple), steward TrustSet(SetAuth)].
    let mut wave3_batches = Vec::<WaveBatchItem<'_>>::new();
    for chunk in split_batch_chunks(&cred_accept_entries) {
        let mut inner_legs = Vec::with_capacity(chunk.len());
        let mut signer_indices = BTreeSet::new();
        for (s_idx, leg) in chunk {
            signer_indices.insert(s_idx);
            inner_legs.push(leg);
        }
        let extra_signers: Vec<&StandAloneAccount> = signer_indices
            .into_iter()
            .map(|i| &seat_accounts[i])
            .collect();
        wave3_batches.push(WaveBatchItem {
            outer_signer: &steward_account,
            inner_templates: inner_legs,
            extra_signers,
        });
    }

    let mut all_currencies = Vec::with_capacity(1 + 2 * n);
    all_currencies.push(cred_currency);
    for c in raw_currencies {
        all_currencies.push(c.as_str());
    }
    for c in refined_currencies {
        all_currencies.push(c.as_str());
    }
    let mut pair_entries = Vec::with_capacity(n * all_currencies.len());
    for (s_idx, seat_acc) in seat_accounts.iter().enumerate() {
        for &cur in &all_currencies {
            let seat_leg = json!({
                "TransactionType": "TrustSet",
                "Account": seat_acc.address(),
                "Flags": TF_SET_NO_RIPPLE,
                "LimitAmount": {
                    "currency": cur,
                    "issuer": steward_account.address(),
                    "value": DEFAULT_TRUST_LINE_LIMIT
                }
            });
            let auth_leg = json!({
                "TransactionType": "TrustSet",
                "Account": steward_account.address(),
                "Flags": TF_SET_AUTH,
                "LimitAmount": {
                    "currency": cur,
                    "issuer": seat_acc.address(),
                    "value": "0"
                }
            });
            pair_entries.push((s_idx, [seat_leg, auth_leg]));
        }
    }
    for pair_chunk in pair_entries.chunks(4) {
        let mut flat_legs = Vec::with_capacity(pair_chunk.len() * 2);
        let mut signer_indices = BTreeSet::new();
        for (s_idx, [seat_leg, auth_leg]) in pair_chunk {
            signer_indices.insert(*s_idx);
            flat_legs.push(seat_leg.clone());
            flat_legs.push(auth_leg.clone());
        }
        let extra_signers: Vec<&StandAloneAccount> = signer_indices
            .into_iter()
            .map(|i| &seat_accounts[i])
            .collect();
        wave3_batches.push(WaveBatchItem {
            outer_signer: &steward_account,
            inner_templates: flat_legs,
            extra_signers,
        });
    }

    let wave3_res =
        client.submit_batch_wave(wave3_batches, &mut steward_tickets, &mut seat_ticket_map)?;
    total_batches_verified += wave3_res.len();
    total_inner_legs_verified += wave3_res.iter().map(|b| b.inners.len()).sum::<usize>();

    // Refresh pools so seats and steward start Turn 1 with full local ticket caches.
    steward_tickets.refresh_from_ledger(client, steward_account.address())?;
    let mut seat_tickets = Vec::with_capacity(n);
    for seat_acc in &seat_accounts {
        let mut pool = TicketPool::default();
        pool.refresh_from_ledger(client, seat_acc.address())?;
        seat_tickets.push(pool);
    }

    Ok((
        steward_account,
        authority_flags,
        steward_tickets,
        seat_accounts,
        regent_accounts,
        seat_tickets,
        seat_addresses,
        last_credit_tiers,
        last_identities,
        table_domain_id,
        total_batches_verified,
        total_inner_legs_verified,
    ))
}

fn build_turn_window(
    turn: u8,
    open_ripple_close: u64,
    turn_span_ripple_secs: u64,
    cancel_lock_bps: u16,
    schedule: DrandSchedule,
) -> Result<StewardTurnWindow, StewardError> {
    let expected_drand_round = schedule.expected_round_for_turn(Turn(turn))?;
    let beacon_unix = expected_drand_round
        .checked_sub(1)
        .and_then(|off| off.checked_mul(DRAND_QUICKNET_PERIOD_SECS))
        .and_then(|secs| DRAND_QUICKNET_GENESIS_UNIX.checked_add(secs))
        .ok_or_else(|| StewardError::Protocol("drand beacon timestamp overflow".into()))?;
    let commit_close_unix = beacon_unix
        .checked_sub(DRAND_QUICKNET_PERIOD_SECS)
        .ok_or_else(|| StewardError::Protocol("commit_close_unix underflow".into()))?;
    let lock_unix_offset = (schedule
        .turn_period_secs
        .saturating_mul(u64::from(cancel_lock_bps)))
        / 10_000;
    let lock_unix = commit_close_unix.saturating_sub(lock_unix_offset);

    let lock_ripple_offset = (turn_span_ripple_secs
        .saturating_mul(10_000_u64.saturating_sub(u64::from(cancel_lock_bps))))
        / 10_000;
    let lock_ripple_close = open_ripple_close.saturating_add(lock_ripple_offset);
    let commit_close_ripple = open_ripple_close.saturating_add(turn_span_ripple_secs);

    Ok(StewardTurnWindow {
        turn,
        open_ripple_close,
        lock_ripple_close,
        commit_close_ripple,
        lock_unix,
        commit_close_unix,
        beacon_unix,
        expected_drand_round,
    })
}

fn action_actor_seat(action: &MarketAction) -> u8 {
    match action {
        MarketAction::PostOffer { seat, .. }
        | MarketAction::CancelOffer { seat, .. }
        | MarketAction::TownImport { seat, .. }
        | MarketAction::CreateCheck { seat, .. }
        | MarketAction::CancelCheck { seat, .. }
        | MarketAction::CreateEscrow { seat, .. }
        | MarketAction::CancelExpiredEscrow { seat, .. }
        | MarketAction::RecordIntentPledge { seat, .. }
        | MarketAction::StandForOffice { seat, .. } => *seat,
        MarketAction::FlagWashFreeze { inspector, .. } => *inspector,
    }
}

const PREIMAGE_DOMAIN_TAG: &[u8] = b"league-core/preimage/v2";

fn der_preimage_condition_from_digest(digest: &[u8; 32]) -> String {
    // Vault condition fingerprints `PREIMAGE_DOMAIN_TAG || secret` (23 + 32 = 55 = 0x37 bytes).
    let preimage_len = PREIMAGE_DOMAIN_TAG.len() + digest.len();
    format!(
        "A0258020{}8101{:02X}",
        hex::encode_upper(digest),
        preimage_len
    )
}

fn vault_preimage_fulfillment_hex(secret: &[u8; 32]) -> String {
    let mut preimage = Vec::with_capacity(PREIMAGE_DOMAIN_TAG.len() + secret.len());
    preimage.extend_from_slice(PREIMAGE_DOMAIN_TAG);
    preimage.extend_from_slice(secret);
    format!(
        "A0{:02X}80{:02X}{}",
        preimage.len() + 2,
        preimage.len(),
        hex::encode_upper(&preimage)
    )
}

fn credit_tier_credential(tier: CreditTier) -> &'static str {
    match tier {
        CreditTier::Aaa => "CREDIT_AAA",
        CreditTier::Bbb => "CREDIT_BBB",
        CreditTier::B => "CREDIT_B",
        CreditTier::D => "CREDIT_D",
    }
}

fn seat_identity_credential(identity: SeatIdentity) -> &'static str {
    match identity {
        SeatIdentity::Human => "SEAT_HUMAN",
        SeatIdentity::AiSyndicate => "SEAT_AI_SYNDICATE",
    }
}

pub(crate) fn effective_turn_span_secs(
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
) -> u64 {
    turn_span_ripple_secs
        .max(drand_schedule.map_or(0, |s| s.turn_period_secs))
        .max(1)
}

fn deadline_turn_span_secs(
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
    min_floor_secs: u64,
) -> (u64, u64) {
    let per_turn_secs = match drand_schedule {
        Some(s)
            if turn_span_ripple_secs == DEFAULT_TURN_SPAN_RIPPLE_SECS
                && s.turn_period_secs < DEFAULT_TURN_SPAN_RIPPLE_SECS =>
        {
            s.turn_period_secs.max(min_floor_secs)
        }
        Some(s) => turn_span_ripple_secs
            .max(s.turn_period_secs)
            .max(min_floor_secs),
        None => turn_span_ripple_secs.max(min_floor_secs),
    }
    .max(1);
    let slack_secs = if per_turn_secs >= DEFAULT_TURN_SPAN_RIPPLE_SECS {
        120
    } else {
        0
    };
    (per_turn_secs, slack_secs)
}

pub(crate) fn native_escrow_deadlines_ripple(
    base_ripple_close: u64,
    current_turn: u8,
    finish_after_turn: Option<u8>,
    cancel_after_turn: u8,
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
) -> Result<(Option<u64>, u64), StewardError> {
    let (finish_per_turn_secs, _) =
        deadline_turn_span_secs(turn_span_ripple_secs, drand_schedule, 15);
    let (cancel_per_turn_secs, slack_secs) =
        deadline_turn_span_secs(turn_span_ripple_secs, drand_schedule, 60);
    let finish_after_ripple = match finish_after_turn.filter(|&ft| ft > current_turn) {
        Some(ft) => {
            let finish_turns = u64::from(ft.saturating_sub(current_turn));
            let fa = finish_turns
                .checked_mul(finish_per_turn_secs)
                .and_then(|s| base_ripple_close.checked_add(s))
                .ok_or_else(|| StewardError::Protocol("FinishAfter overflow".into()))?;
            let _ = u32::try_from(fa)
                .map_err(|_| StewardError::Protocol("FinishAfter overflow".into()))?;
            Some(fa)
        }
        None => None,
    };
    let cancel_turns = u64::from(cancel_after_turn.saturating_sub(current_turn).max(1));
    let mut cancel_after_ripple = cancel_turns
        .checked_mul(cancel_per_turn_secs)
        .and_then(|s| s.checked_add(slack_secs))
        .and_then(|s| base_ripple_close.checked_add(s))
        .ok_or_else(|| StewardError::Protocol("CancelAfter overflow".into()))?;
    if let Some(fa) = finish_after_ripple {
        cancel_after_ripple = cancel_after_ripple.max(fa.saturating_add(1));
    }
    let _ = u32::try_from(cancel_after_ripple)
        .map_err(|_| StewardError::Protocol("CancelAfter overflow".into()))?;
    Ok((finish_after_ripple, cancel_after_ripple))
}

pub(crate) fn native_check_expiration_ripple(
    base_ripple_close: u64,
    current_turn: u8,
    expiration_turn: u8,
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
) -> Result<u32, StewardError> {
    let (per_turn_secs, slack_secs) =
        deadline_turn_span_secs(turn_span_ripple_secs, drand_schedule, 120);
    let remaining_turns = u64::from(expiration_turn.saturating_sub(current_turn).max(1));
    let total = remaining_turns
        .checked_mul(per_turn_secs)
        .and_then(|s| s.checked_add(slack_secs))
        .and_then(|s| base_ripple_close.checked_add(s))
        .ok_or_else(|| StewardError::Protocol("Check expiration overflow".into()))?;
    u32::try_from(total).map_err(|_| StewardError::Protocol("Check expiration overflow".into()))
}

pub(crate) fn commit_escrow_cancel_after_ripple(
    base_ripple_close: u64,
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
) -> Result<u32, StewardError> {
    let per_turn_secs = effective_turn_span_secs(turn_span_ripple_secs, drand_schedule);
    let slack_secs = per_turn_secs.min(120);
    let offset = per_turn_secs.saturating_add(slack_secs).max(3_600);
    let total = base_ripple_close
        .checked_add(offset)
        .ok_or_else(|| StewardError::Protocol("commit Escrow CancelAfter overflow".into()))?;
    u32::try_from(total)
        .map_err(|_| StewardError::Protocol("commit Escrow CancelAfter overflow".into()))
}

pub(crate) fn charter_credential_expiration_ripple(
    base_ripple_close: u64,
    remaining_turns: u64,
    turn_span_ripple_secs: u64,
    drand_schedule: Option<DrandSchedule>,
) -> Result<u32, StewardError> {
    let per_turn_secs = effective_turn_span_secs(turn_span_ripple_secs, drand_schedule);
    let total_secs = remaining_turns
        .max(1)
        .checked_mul(per_turn_secs)
        .and_then(|s| s.checked_add(3_600))
        .and_then(|s| base_ripple_close.checked_add(s))
        .ok_or_else(|| StewardError::Protocol("charter expiry overflow".into()))?;
    u32::try_from(total_secs).map_err(|_| StewardError::Protocol("charter expiry overflow".into()))
}

fn delete_credential_if_present<C: StewardLedgerClient>(
    client: &C,
    issuer: &StandAloneAccount,
    subject_address: &str,
    credential_type_ascii: &str,
) -> Result<(), StewardError> {
    match delete_credential(client, issuer, subject_address, credential_type_ascii) {
        Ok(()) => Ok(()),
        Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
            if result == "tecNO_ENTRY" =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn public_sweep_receipt_from_turn_engine_receipt(
    raw: &league_core::SweepReceipt,
) -> PublicSweepReceipt {
    let _ = eval_vrf_alpha;
    PublicSweepReceipt {
        turn: raw.turn,
        non_reveal_seats: raw.non_reveal_seats.clone(),
        regent_acted_seats: raw.regent_acted_seats.clone(),
        converted_to_ai: raw.converted_to_ai.clone(),
        escrows_finished: raw.escrows_finished.clone(),
        escrows_cancelled_or_forfeited: raw.escrows_cancelled_or_forfeited.clone(),
        atomic_swaps_settled: raw.atomic_swaps_settled,
        converter_batches_run: raw.converter_batches_run,
        converter_orders_clamped: raw.converter_orders_clamped,
        checks_cashed: raw.checks_cashed.clone(),
        checks_bounced: raw.checks_bounced.clone(),
        cartel_evictions: raw.cartel_evictions.clone(),
        projects_completed: raw.projects_completed,
        project_orders_clamped: raw.project_orders_clamped,
        total_upkeep_shortfall_debt: raw.total_upkeep_shortfall_debt,
        total_spoilage_clawed_back: raw.total_spoilage_clawed_back,
        broken_promises: raw.broken_promises.clone(),
        elected_officers: raw.elected_officers,
        charters_awarded: raw.charters_awarded.clone(),
        public_forecasts: raw.public_forecasts.clone(),
        newly_activated_shocks: raw.newly_activated_shocks.clone(),
        cred_debt_repaid: raw.cred_debt_repaid,
        charter_cred_burned: raw.charter_cred_burned,
        town_import_cred_spent: raw.town_import_cred_spent,
        works_stipend_cred_minted: raw.works_stipend_cred_minted,
        batch_trades_cleared: raw.batch_trades_cleared,
        fills: raw.fills.clone(),
        wash_freeze_settlements: raw.wash_freeze_settlements.clone(),
        season_closed: raw.season_closed,
        pbrs_deltas: raw.pbrs_deltas.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use league_core::{
        CharterBidOrder, CharterRole, CheckProposal, ConverterRunOrder, CouncilPlatform,
        CouncilVoteBallot, EscrowFinishUnlock, EscrowProposal, HARD_TURN_CAP, OfferProposal,
        OfferSide, PreimageSecret, RevealSalt, SealedOrderBundle, TableId, UNIT_SCALE,
        compute_order_commitment, compute_preimage_condition,
    };
    use league_ledger::client::{Transport, decode_hex, transaction_hash};
    use league_standalone::amendment_id_hex;
    use league_standalone::client::StandAlone;
    use league_standalone::{MAINNET_MATCHED_AMENDMENTS, STANDALONE_NETWORK_ID};
    use serde::Deserialize;
    use xrpl::core::binarycodec::decode;

    use super::*;
    use crate::amount::parse_iou_milli_exact;
    use crate::codec::{
        LSF_ALLOW_TRUSTLINE_CLAWBACK, LSF_ALLOW_TRUSTLINE_LOCKING, LSF_DEFAULT_RIPPLE,
        LSF_DISALLOW_XRP, LSF_REQUIRE_AUTH, submit_batch_all_or_nothing,
    };

    #[derive(Default)]
    struct SimState {
        ledger_seq: u64,
        close_time: u64,
        testnet_mode: bool,
        testnet_check_funded: bool,
        rewind_next: bool,
        force_batch_inner_fail: bool,
        strict_accounts: bool,
        funded_accounts: BTreeSet<String>,
        account_seq: BTreeMap<String, u32>,
        open_seq: BTreeMap<String, u32>,
        account_flags: BTreeMap<String, u32>,
        tickets: BTreeMap<String, Vec<u32>>,
        open_tickets: BTreeMap<String, Vec<u32>>,
        pending_open_txs: Vec<(String, bool, u32, String, Value)>,
        // (holder, issuer, currency) -> milli
        lines: BTreeMap<(String, String, String), Units>,
        escrows: BTreeMap<(String, u32), (String, String, Units, String)>, // (owner, seq) -> (dest, currency, amt, cond)
        escrow_prev_txs: BTreeMap<(String, u32), String>,
        checks: BTreeMap<String, (String, String, String, Units)>, // check_id -> (drawer, dest, currency, max)
        check_prev_txs: BTreeMap<String, String>,
        txs: BTreeMap<String, Value>,
        credentials: BTreeSet<(String, String, String)>,
        credential_expirations: BTreeMap<(String, String, String), Option<u32>>,
        permissioned_domains: BTreeMap<String, (String, Value)>,
        obj_seq: u64,
        enable_consensus_headers: bool,
        strict_escrow_finish_target: bool,
        strict_escrow_cancel_target: bool,
        strict_check_cash_target: bool,
        strict_credential_delete_missing: bool,
        fail_credential_delete_result: Option<String>,
        fail_credential_delete_transport: bool,
        ledger_history: BTreeMap<u64, u64>,
        fail_submit_skip: usize,
        fail_next_submits: usize,
        fail_account_objects: bool,
    }

    #[derive(Clone)]
    pub(crate) struct ScriptedXrplNode {
        state: std::rc::Rc<RefCell<SimState>>,
    }

    impl ScriptedXrplNode {
        pub(crate) fn new() -> Self {
            let mut ledger_history = BTreeMap::new();
            ledger_history.insert(2, 815_000_000);
            Self {
                state: std::rc::Rc::new(RefCell::new(SimState {
                    ledger_seq: 2,
                    close_time: 815_000_000,
                    ledger_history,
                    ..SimState::default()
                })),
            }
        }

        pub(crate) fn new_testnet_mode(treasury_addr: &str) -> Self {
            let mut funded = BTreeSet::new();
            funded.insert(treasury_addr.to_owned());
            let mut ledger_history = BTreeMap::new();
            ledger_history.insert(50, 815_000_000);
            Self {
                state: std::rc::Rc::new(RefCell::new(SimState {
                    ledger_seq: 50,
                    close_time: 815_000_000,
                    testnet_mode: true,
                    testnet_check_funded: true,
                    funded_accounts: funded,
                    ledger_history,
                    ..SimState::default()
                })),
            }
        }

        pub(crate) fn set_close_time(&self, close_time: u64) {
            let mut st = self.state.borrow_mut();
            st.close_time = close_time;
            let seq = st.ledger_seq;
            st.ledger_history.insert(seq, close_time);
        }

        pub(crate) fn set_consensus_headers_enabled(&self, enabled: bool) {
            let mut st = self.state.borrow_mut();
            st.enable_consensus_headers = enabled;
            let seq = st.ledger_seq;
            let ct = st.close_time;
            st.ledger_history.insert(seq, ct);
        }

        pub(crate) fn set_fail_after_submits(&self, skip: usize, count: usize) {
            let mut st = self.state.borrow_mut();
            st.fail_submit_skip = skip;
            st.fail_next_submits = count;
        }

        pub(crate) fn set_fail_account_objects(&self, fail: bool) {
            self.state.borrow_mut().fail_account_objects = fail;
        }

        pub(crate) fn set_strict_escrow_finish_target(&self, strict: bool) {
            self.state.borrow_mut().strict_escrow_finish_target = strict;
        }

        #[allow(dead_code)]
        pub(crate) fn set_strict_escrow_cancel_target(&self, strict: bool) {
            self.state.borrow_mut().strict_escrow_cancel_target = strict;
        }

        pub(crate) fn set_strict_check_cash_target(&self, strict: bool) {
            self.state.borrow_mut().strict_check_cash_target = strict;
        }

        pub(crate) fn has_credential(
            &self,
            issuer: &str,
            subject: &str,
            cred_type_ascii: &str,
        ) -> bool {
            let ct = hex::encode_upper(cred_type_ascii.as_bytes());
            self.state
                .borrow()
                .credentials
                .contains(&(issuer.to_owned(), subject.to_owned(), ct))
        }

        pub(crate) fn credential_expiration(
            &self,
            issuer: &str,
            subject: &str,
            cred_type_ascii: &str,
        ) -> Option<u32> {
            let ct = hex::encode_upper(cred_type_ascii.as_bytes());
            self.state
                .borrow()
                .credential_expirations
                .get(&(issuer.to_owned(), subject.to_owned(), ct))
                .copied()
                .flatten()
        }

        pub(crate) fn set_strict_credential_delete_missing(&self, strict: bool) {
            self.state.borrow_mut().strict_credential_delete_missing = strict;
        }

        pub(crate) fn set_fail_credential_delete_result(&self, result: Option<String>) {
            self.state.borrow_mut().fail_credential_delete_result = result;
        }

        pub(crate) fn set_fail_credential_delete_transport(&self, fail: bool) {
            self.state.borrow_mut().fail_credential_delete_transport = fail;
        }

        pub(crate) fn wipe_to_fresh_testnet(&self, treasury_addr: &str) {
            let mut st = self.state.borrow_mut();
            st.ledger_seq = 2;
            st.close_time = 815_000_000;
            st.ledger_history.clear();
            st.ledger_history.insert(2, 815_000_000);
            st.fail_submit_skip = 0;
            st.fail_next_submits = 0;
            st.rewind_next = false;
            st.force_batch_inner_fail = false;
            st.strict_escrow_finish_target = false;
            st.strict_escrow_cancel_target = false;
            st.strict_check_cash_target = false;
            st.strict_credential_delete_missing = false;
            st.fail_credential_delete_result = None;
            st.fail_credential_delete_transport = false;
            st.testnet_check_funded = true;
            st.funded_accounts.clear();
            st.funded_accounts.insert(treasury_addr.to_owned());
            st.account_seq.clear();
            st.open_seq.clear();
            st.account_flags.clear();
            st.tickets.clear();
            st.open_tickets.clear();
            st.pending_open_txs.clear();
            st.lines.clear();
            st.escrows.clear();
            st.escrow_prev_txs.clear();
            st.checks.clear();
            st.check_prev_txs.clear();
            st.txs.clear();
            st.credentials.clear();
            st.credential_expirations.clear();
            st.permissioned_domains.clear();
            st.obj_seq = 0;
        }

        fn wipe_to_fresh_genesis(&self) {
            let mut st = self.state.borrow_mut();
            st.ledger_seq = 2;
            st.close_time = 815_000_000;
            st.ledger_history.clear();
            st.ledger_history.insert(2, 815_000_000);
            st.fail_submit_skip = 0;
            st.fail_next_submits = 0;
            st.rewind_next = false;
            st.force_batch_inner_fail = false;
            st.strict_escrow_finish_target = false;
            st.strict_escrow_cancel_target = false;
            st.strict_check_cash_target = false;
            st.strict_credential_delete_missing = false;
            st.fail_credential_delete_result = None;
            st.fail_credential_delete_transport = false;
            st.strict_accounts = true;
            st.funded_accounts.clear();
            st.funded_accounts
                .insert(league_standalone::GENESIS_ACCOUNT_ADDRESS.to_string());
            st.account_seq.clear();
            st.open_seq.clear();
            st.account_flags.clear();
            st.tickets.clear();
            st.open_tickets.clear();
            st.pending_open_txs.clear();
            st.lines.clear();
            st.escrows.clear();
            st.escrow_prev_txs.clear();
            st.checks.clear();
            st.check_prev_txs.clear();
            st.txs.clear();
            st.credentials.clear();
            st.credential_expirations.clear();
            st.permissioned_domains.clear();
            st.obj_seq = 0;
        }

        fn apply_single_tx(
            st: &mut SimState,
            tx_json: &Value,
            tx_hash: &str,
            parent_batch_id: Option<&str>,
        ) -> (String, Value) {
            let tx_type = tx_json
                .get("TransactionType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let account = tx_json
                .get("Account")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let seq = tx_json.get("Sequence").and_then(Value::as_u64).unwrap_or(0) as u32;
            let ticket_seq = tx_json.get("TicketSequence").and_then(Value::as_u64);
            let effective_seq = if seq == 0 {
                ticket_seq.unwrap_or(0) as u32
            } else {
                seq
            };
            if let Some(t) = ticket_seq {
                if let Some(list) = st.tickets.get_mut(&account) {
                    list.retain(|&v| u64::from(v) != t);
                }
            } else if seq > 0 {
                st.account_seq.insert(account.clone(), seq + 1);
            }

            let mut meta = json!({ "TransactionResult": "tesSUCCESS" });
            let mut result_code = "tesSUCCESS".to_string();

            match tx_type {
                "AccountSet" => {
                    if let Some(flag) = tx_json.get("SetFlag").and_then(Value::as_u64) {
                        let bit = match flag as u32 {
                            2 => LSF_REQUIRE_AUTH,
                            3 => LSF_DISALLOW_XRP,
                            8 => LSF_DEFAULT_RIPPLE,
                            16 => LSF_ALLOW_TRUSTLINE_CLAWBACK,
                            17 => LSF_ALLOW_TRUSTLINE_LOCKING,
                            _ => 0,
                        };
                        let cur = st.account_flags.get(&account).copied().unwrap_or(0);
                        st.account_flags.insert(account.clone(), cur | bit);
                    }
                }
                "TicketCreate" => {
                    let count = tx_json
                        .get("TicketCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    let base = effective_seq + 1;
                    let list = st.tickets.entry(account.clone()).or_default();
                    for i in 0..count {
                        list.push(base + i);
                    }
                    st.account_seq.insert(account.clone(), base + count);
                }
                "TrustSet" => {
                    if let Some(lim) = tx_json.get("LimitAmount") {
                        let peer = lim
                            .get("issuer")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let cur = lim
                            .get("currency")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let flags =
                            tx_json.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
                        if (flags & crate::codec::TF_SET_AUTH) == 0 {
                            st.lines
                                .entry((account.clone(), peer.to_string(), cur.to_string()))
                                .or_insert(0);
                        }
                    }
                }
                "Payment" => {
                    if let Some(amt_obj) = tx_json.get("Amount").and_then(Value::as_object) {
                        let dest = tx_json
                            .get("Destination")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let cur = amt_obj
                            .get("currency")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let issuer = amt_obj
                            .get("issuer")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let val = amt_obj
                            .get("value")
                            .and_then(Value::as_str)
                            .and_then(|s| parse_iou_milli_exact(s).ok())
                            .unwrap_or(0);
                        if account == issuer {
                            let prev = st
                                .lines
                                .get(&(dest.clone(), issuer.clone(), cur.clone()))
                                .copied()
                                .unwrap_or(0);
                            st.lines.insert((dest, issuer, cur), prev + val);
                        } else if dest == issuer {
                            let prev = st
                                .lines
                                .get(&(account.clone(), issuer.clone(), cur.clone()))
                                .copied()
                                .unwrap_or(0);
                            st.lines.insert((account.clone(), issuer, cur), prev - val);
                        }
                    } else if tx_json.get("Amount").and_then(Value::as_str).is_some() {
                        let dest = tx_json
                            .get("Destination")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if !dest.is_empty() {
                            st.funded_accounts.insert(dest.clone());
                            st.account_seq.entry(dest).or_insert(1);
                        }
                    }
                }
                "Clawback" => {
                    if let Some(amt_obj) = tx_json.get("Amount").and_then(Value::as_object) {
                        let holder = amt_obj
                            .get("issuer")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let cur = amt_obj
                            .get("currency")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let val = amt_obj
                            .get("value")
                            .and_then(Value::as_str)
                            .and_then(|s| parse_iou_milli_exact(s).ok())
                            .unwrap_or(0);
                        let prev = st
                            .lines
                            .get(&(holder.clone(), account.clone(), cur.clone()))
                            .copied()
                            .unwrap_or(0);
                        let taken = prev.min(val);
                        st.lines
                            .insert((holder, account.clone(), cur), prev - taken);
                    }
                }
                "EscrowCreate" => {
                    let dest = tx_json
                        .get("Destination")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let cond = tx_json
                        .get("Condition")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(amt_obj) = tx_json.get("Amount").and_then(Value::as_object) {
                        let cur = amt_obj
                            .get("currency")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let issuer = amt_obj
                            .get("issuer")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let val = amt_obj
                            .get("value")
                            .and_then(Value::as_str)
                            .and_then(|s| parse_iou_milli_exact(s).ok())
                            .unwrap_or(0);
                        let prev = st
                            .lines
                            .get(&(account.clone(), issuer.clone(), cur.clone()))
                            .copied()
                            .unwrap_or(0);
                        st.lines
                            .insert((account.clone(), issuer.clone(), cur.clone()), prev - val);
                        st.escrows
                            .insert((account.clone(), effective_seq), (dest, cur, val, issuer));
                    } else {
                        st.escrows.insert(
                            (account.clone(), effective_seq),
                            (dest, "XRP".to_string(), 1, cond),
                        );
                    }
                    st.escrow_prev_txs
                        .insert((account.clone(), effective_seq), tx_hash.to_string());
                }
                "EscrowFinish" => {
                    let owner = tx_json
                        .get("Owner")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let offer_seq = tx_json
                        .get("OfferSequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    if let Some((dest, cur, val, issuer)) =
                        st.escrows.remove(&(owner.clone(), offer_seq))
                    {
                        st.escrow_prev_txs.remove(&(owner, offer_seq));
                        if cur != "XRP" {
                            let prev = st
                                .lines
                                .get(&(dest.clone(), issuer.clone(), cur.clone()))
                                .copied()
                                .unwrap_or(0);
                            st.lines.insert((dest, issuer, cur), prev + val);
                        }
                    } else if st.strict_escrow_finish_target {
                        result_code = "tecNO_TARGET".to_string();
                        meta = json!({ "TransactionResult": "tecNO_TARGET" });
                    }
                }
                "EscrowCancel" => {
                    let owner = tx_json
                        .get("Owner")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let offer_seq = tx_json
                        .get("OfferSequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    if let Some((_, cur, val, issuer)) =
                        st.escrows.remove(&(owner.clone(), offer_seq))
                    {
                        st.escrow_prev_txs.remove(&(owner.clone(), offer_seq));
                        if cur != "XRP" {
                            let prev = st
                                .lines
                                .get(&(owner.clone(), issuer.clone(), cur.clone()))
                                .copied()
                                .unwrap_or(0);
                            st.lines.insert((owner, issuer, cur), prev + val);
                        }
                    } else if st.strict_escrow_cancel_target {
                        result_code = "tecNO_TARGET".to_string();
                        meta = json!({ "TransactionResult": "tecNO_TARGET" });
                    }
                }
                "CheckCreate" => {
                    st.obj_seq += 1;
                    let cid = format!("{:064X}", st.obj_seq);
                    let dest = tx_json
                        .get("Destination")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let max_val = tx_json
                        .get("SendMax")
                        .and_then(|s| s.get("value"))
                        .and_then(Value::as_str)
                        .and_then(|s| parse_iou_milli_exact(s).ok())
                        .unwrap_or(0);
                    let cur = tx_json
                        .get("SendMax")
                        .and_then(|s| s.get("currency"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    st.checks
                        .insert(cid.clone(), (account.clone(), dest, cur, max_val));
                    st.check_prev_txs.insert(cid.clone(), tx_hash.to_string());
                    meta = json!({
                        "TransactionResult": "tesSUCCESS",
                        "AffectedNodes": [{
                            "CreatedNode": {
                                "LedgerEntryType": "Check",
                                "LedgerIndex": cid
                            }
                        }]
                    });
                }
                "CheckCash" => {
                    let cid = tx_json
                        .get("CheckID")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some((drawer, dest, cur, _)) = st.checks.get(&cid).cloned() {
                        let issuer = tx_json
                            .get("Amount")
                            .and_then(|a| a.get("issuer"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let val = tx_json
                            .get("Amount")
                            .and_then(|a| a.get("value"))
                            .and_then(Value::as_str)
                            .and_then(|s| parse_iou_milli_exact(s).ok())
                            .unwrap_or(0);
                        let have = st
                            .lines
                            .get(&(drawer.clone(), issuer.clone(), cur.clone()))
                            .copied()
                            .unwrap_or(0);
                        if have < val {
                            result_code = "tecPATH_PARTIAL".to_string();
                            meta = json!({ "TransactionResult": "tecPATH_PARTIAL" });
                        } else {
                            st.checks.remove(&cid);
                            st.check_prev_txs.remove(&cid);
                            st.lines
                                .insert((drawer, issuer.clone(), cur.clone()), have - val);
                            let dst_prev = st
                                .lines
                                .get(&(dest.clone(), issuer.clone(), cur.clone()))
                                .copied()
                                .unwrap_or(0);
                            st.lines.insert((dest, issuer, cur), dst_prev + val);
                        }
                    } else if st.strict_check_cash_target {
                        result_code = "tecNO_ENTRY".to_string();
                        meta = json!({ "TransactionResult": "tecNO_ENTRY" });
                    }
                }
                "CheckCancel" => {
                    let cid = tx_json
                        .get("CheckID")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let removed = st.checks.remove(cid).is_some();
                    st.check_prev_txs.remove(cid);
                    if !removed && st.strict_check_cash_target {
                        result_code = "tecNO_ENTRY".to_string();
                        meta = json!({ "TransactionResult": "tecNO_ENTRY" });
                    }
                }
                "CredentialCreate" => {
                    let subj = tx_json
                        .get("Subject")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let ct = tx_json
                        .get("CredentialType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let exp = tx_json
                        .get("Expiration")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let key = (account.clone(), subj, ct);
                    if !st.credentials.insert(key.clone()) {
                        result_code = "tecDUPLICATE".to_string();
                        meta = json!({ "TransactionResult": "tecDUPLICATE" });
                    } else {
                        st.credential_expirations.insert(key, exp);
                    }
                }
                "CredentialDelete" => {
                    let issuer = tx_json
                        .get("Issuer")
                        .and_then(Value::as_str)
                        .unwrap_or(&account)
                        .to_string();
                    let subj = tx_json
                        .get("Subject")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let ct = tx_json
                        .get("CredentialType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let key = (issuer, subj, ct);
                    if let Some(forced) = st.fail_credential_delete_result.clone() {
                        result_code = forced.clone();
                        meta = json!({ "TransactionResult": forced });
                    } else {
                        let removed = st.credentials.remove(&key);
                        st.credential_expirations.remove(&key);
                        if !removed && st.strict_credential_delete_missing {
                            result_code = "tecNO_ENTRY".to_string();
                            meta = json!({ "TransactionResult": "tecNO_ENTRY" });
                        }
                    }
                }
                "PermissionedDomainSet" => {
                    let did = if let Some(existing_did) =
                        tx_json.get("DomainID").and_then(Value::as_str)
                    {
                        existing_did.to_string()
                    } else {
                        st.obj_seq += 1;
                        format!("{:064X}", st.obj_seq)
                    };
                    if let Some(accepted) = tx_json.get("AcceptedCredentials") {
                        st.permissioned_domains
                            .insert(did.clone(), (account.clone(), accepted.clone()));
                    }
                    meta = json!({
                        "TransactionResult": "tesSUCCESS",
                        "AffectedNodes": [{
                            "CreatedNode": {
                                "LedgerEntryType": "PermissionedDomain",
                                "LedgerIndex": did
                            }
                        }]
                    });
                }
                _ => {}
            }

            let mut stored_tx = tx_json.clone();
            if let Some(pid) = parent_batch_id {
                stored_tx["ParentBatchID"] = Value::String(pid.to_string());
                if st.force_batch_inner_fail {
                    result_code = "tecUNFUNDED_PAYMENT".to_string();
                    meta = json!({ "TransactionResult": "tecUNFUNDED_PAYMENT" });
                }
            }
            let record = json!({
                "status": "success",
                "validated": true,
                "ledger_index": st.ledger_seq,
                "tx_json": stored_tx,
                "hash": tx_hash,
                "meta": meta
            });
            st.txs.insert(tx_hash.to_string(), record);
            (result_code, meta)
        }
    }

    impl Transport for ScriptedXrplNode {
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
            let mut st = self.state.borrow_mut();
            match method {
                "server_info" => {
                    if st.testnet_mode {
                        st.ledger_seq += 1;
                        st.close_time += 4;
                        let seq_now = st.ledger_seq;
                        let ct_now = st.close_time;
                        st.ledger_history.insert(seq_now, ct_now);
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "info": {
                                    "network_id": league_ledger::TESTNET_NETWORK_ID,
                                    "complete_ledgers": "1-999999",
                                    "build_version": "3.5.0-rc6",
                                    "validated_ledger": {
                                        "seq": st.ledger_seq,
                                        "close_time": st.close_time,
                                        "close_time_resolution": 10,
                                        "close_flags": 0,
                                        "reserve_base_xrp": 1.0,
                                        "reserve_inc_xrp": 0.2
                                    }
                                }
                            }
                        }))
                    } else {
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "info": {
                                    "network_id": STANDALONE_NETWORK_ID,
                                    "validation_quorum": 0,
                                    "peers": 0,
                                    "server_state": "full",
                                    "build_version": "3.4.1"
                                }
                            }
                        }))
                    }
                }
                "feature" => {
                    if st.testnet_mode {
                        let mut features = serde_json::Map::new();
                        for (idx, name) in league_ledger::TESTNET_REQUIRED_AMENDMENTS
                            .iter()
                            .enumerate()
                        {
                            features.insert(
                                format!("{idx:064X}"),
                                json!({ "name": name, "enabled": true, "supported": true }),
                            );
                        }
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "features": Value::Object(features)
                            }
                        }))
                    } else {
                        let mut map = serde_json::Map::new();
                        map.insert("status".into(), json!("success"));
                        for name in MAINNET_MATCHED_AMENDMENTS {
                            map.insert(
                                amendment_id_hex(name),
                                json!({ "name": name, "enabled": true, "supported": true }),
                            );
                        }
                        Ok(json!({ "result": Value::Object(map) }))
                    }
                }
                "fee" => Ok(json!({
                    "result": {
                        "status": "success",
                        "drops": {
                            "base_fee": "10",
                            "minimum_fee": "10",
                            "open_ledger_fee": "12"
                        },
                        "levels": {
                            "reference_level": "256",
                            "minimum_level": "256",
                            "open_ledger_level": "256"
                        }
                    }
                })),
                "ledger" => {
                    let req_seq_opt = params.get("ledger_index").and_then(Value::as_u64);
                    if st.testnet_mode && req_seq_opt.is_none() {
                        st.ledger_seq += 1;
                        st.close_time += 4;
                        let seq_now = st.ledger_seq;
                        let ct_now = st.close_time;
                        st.ledger_history.insert(seq_now, ct_now);
                    }
                    let seq = if let Some(req_seq) = req_seq_opt {
                        req_seq
                    } else if st.rewind_next {
                        st.rewind_next = false;
                        1
                    } else {
                        st.ledger_seq
                    };
                    let close_t = if st.enable_consensus_headers {
                        if let Some(&recorded) = st.ledger_history.get(&seq) {
                            recorded
                        } else if req_seq_opt.is_some() {
                            return Ok(json!({
                                "result": {
                                    "status": "error",
                                    "error": "lgrNotFound"
                                }
                            }));
                        } else {
                            st.close_time
                        }
                    } else {
                        st.close_time
                    };
                    let mut ledger_obj = json!({
                        "ledger_index": seq,
                        "close_time": close_t,
                        "close_time_resolution": 10,
                        "close_flags": 0
                    });
                    if st.enable_consensus_headers {
                        ledger_obj["ledger_hash"] = Value::String(format!("{seq:064X}"));
                        ledger_obj["parent_hash"] =
                            Value::String(format!("{:064X}", seq.saturating_sub(1)));
                    }
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "ledger_index": seq,
                            "ledger": ledger_obj
                        }
                    }))
                }
                "ledger_accept" => {
                    if st.testnet_mode {
                        return Err("ledger_accept MUST NEVER be called on Testnet".to_owned());
                    }
                    st.ledger_seq += 1;
                    st.close_time += 10;
                    let seq_now = st.ledger_seq;
                    let ct_now = st.close_time;
                    st.ledger_history.insert(seq_now, ct_now);
                    if st.strict_accounts {
                        let mut pending = std::mem::take(&mut st.pending_open_txs);
                        pending.sort_by(|a, b| {
                            a.0.cmp(&b.0)
                                .then_with(|| a.1.cmp(&b.1))
                                .then_with(|| a.2.cmp(&b.2))
                                .then_with(|| a.3.cmp(&b.3))
                        });
                        for (acct, is_ticket, eff_seq, tx_hash, decoded) in pending {
                            if !st.funded_accounts.contains(&acct) {
                                continue;
                            }
                            let outer_ok = if is_ticket {
                                st.tickets
                                    .get(&acct)
                                    .is_some_and(|list| list.contains(&eff_seq))
                            } else {
                                eff_seq == st.account_seq.get(&acct).copied().unwrap_or(1)
                            };
                            if !outer_ok {
                                continue;
                            }
                            let tx_type = decoded
                                .get("TransactionType")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if tx_type == "Batch" {
                                let mut tmp_seq = st.account_seq.clone();
                                let mut tmp_tickets = st.tickets.clone();
                                if is_ticket {
                                    if let Some(list) = tmp_tickets.get_mut(&acct) {
                                        list.retain(|&v| v != eff_seq);
                                    }
                                } else {
                                    tmp_seq.insert(acct.clone(), eff_seq + 1);
                                }
                                let mut batch_ok = true;
                                if let Some(inners) =
                                    decoded.get("RawTransactions").and_then(Value::as_array)
                                {
                                    for wrapper in inners {
                                        if let Some(inner) = wrapper.get("RawTransaction") {
                                            let inner_acct = inner
                                                .get("Account")
                                                .and_then(Value::as_str)
                                                .unwrap_or_default();
                                            if let Some(t) =
                                                inner.get("TicketSequence").and_then(Value::as_u64)
                                            {
                                                let t_u32 = t as u32;
                                                let has_t = tmp_tickets
                                                    .get(inner_acct)
                                                    .is_some_and(|list| list.contains(&t_u32));
                                                if !has_t {
                                                    batch_ok = false;
                                                    break;
                                                }
                                                if let Some(list) = tmp_tickets.get_mut(inner_acct)
                                                {
                                                    list.retain(|&v| v != t_u32);
                                                }
                                            } else if let Some(s) =
                                                inner.get("Sequence").and_then(Value::as_u64)
                                                && s > 0
                                            {
                                                let expected =
                                                    tmp_seq.get(inner_acct).copied().unwrap_or(1);
                                                if (s as u32) != expected {
                                                    batch_ok = false;
                                                    break;
                                                }
                                                tmp_seq
                                                    .insert(inner_acct.to_string(), (s as u32) + 1);
                                            }
                                        }
                                    }
                                }
                                if !batch_ok {
                                    continue;
                                }
                                if is_ticket {
                                    if let Some(list) = st.tickets.get_mut(&acct) {
                                        list.retain(|&v| v != eff_seq);
                                    }
                                } else {
                                    st.account_seq.insert(acct.clone(), eff_seq + 1);
                                }
                                if let Some(inners) =
                                    decoded.get("RawTransactions").and_then(Value::as_array)
                                {
                                    for wrapper in inners {
                                        if let Some(inner) = wrapper.get("RawTransaction") {
                                            let inner_blob = xrpl::core::binarycodec::encode(inner)
                                                .map_err(|e| format!("inner encode: {e:?}"))?;
                                            let inner_bytes = decode_hex(&inner_blob)
                                                .map_err(|e| e.to_string())?;
                                            let inner_hash = transaction_hash(&inner_bytes);
                                            let _ = Self::apply_single_tx(
                                                &mut st,
                                                inner,
                                                &inner_hash,
                                                Some(&tx_hash),
                                            );
                                        }
                                    }
                                }
                                let outer_record = json!({
                                    "status": "success",
                                    "validated": true,
                                    "ledger_index": st.ledger_seq,
                                    "tx_json": decoded,
                                    "hash": tx_hash,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                });
                                st.txs.insert(tx_hash, outer_record);
                            } else {
                                let _ = Self::apply_single_tx(&mut st, &decoded, &tx_hash, None);
                            }
                        }
                        st.open_seq = st.account_seq.clone();
                        st.open_tickets = st.tickets.clone();
                    }
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "ledger_current_index": st.ledger_seq + 1
                        }
                    }))
                }
                "account_info" => {
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if (st.strict_accounts || st.testnet_check_funded)
                        && !st.funded_accounts.contains(&acct)
                    {
                        return Ok(json!({
                            "result": {
                                "status": "error",
                                "error": "actNotFound"
                            }
                        }));
                    }
                    let use_open =
                        params.get("ledger_index").and_then(Value::as_str) == Some("current");
                    let seq = if use_open && st.strict_accounts {
                        st.open_seq
                            .get(&acct)
                            .copied()
                            .unwrap_or_else(|| st.account_seq.get(&acct).copied().unwrap_or(1))
                    } else {
                        st.account_seq.get(&acct).copied().unwrap_or(1)
                    };
                    let flags = st.account_flags.get(&acct).copied().unwrap_or(0);
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "account_data": {
                                "Account": acct,
                                "Sequence": seq,
                                "Flags": flags,
                                "Balance": "500000000"
                            }
                        }
                    }))
                }
                "account_objects" => {
                    if st.fail_account_objects {
                        return Err("simulated account_objects rpc outage".to_owned());
                    }
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let obj_type = params.get("type").and_then(Value::as_str);
                    let mut objs: Vec<Value> = Vec::new();
                    if obj_type.is_none() || obj_type == Some("ticket") {
                        objs.extend(
                            st.tickets.get(acct).into_iter().flatten().map(
                                |t| json!({ "LedgerEntryType": "Ticket", "TicketSequence": t }),
                            ),
                        );
                    }
                    if obj_type.is_none() || obj_type == Some("escrow") {
                        for ((owner, seq), (dest, cur, _val, cond_or_issuer)) in &st.escrows {
                            if owner == acct {
                                let mut entry = json!({
                                    "LedgerEntryType": "Escrow",
                                    "Account": owner,
                                    "Destination": dest,
                                    "OfferSequence": seq,
                                });
                                if let Some(prev_tx) =
                                    st.escrow_prev_txs.get(&(owner.clone(), *seq))
                                {
                                    entry["PreviousTxnID"] = Value::String(prev_tx.clone());
                                }
                                if cur == "XRP" && !cond_or_issuer.is_empty() {
                                    entry["Condition"] = Value::String(cond_or_issuer.clone());
                                }
                                objs.push(entry);
                            }
                        }
                    }
                    if obj_type == Some("check") {
                        for (cid, (drawer, dest, _cur, _max_val)) in &st.checks {
                            if drawer == acct {
                                let mut entry = json!({
                                    "LedgerEntryType": "Check",
                                    "Account": drawer,
                                    "Destination": dest,
                                    "index": cid,
                                });
                                if let Some(prev_tx) = st.check_prev_txs.get(cid) {
                                    entry["PreviousTxnID"] = Value::String(prev_tx.clone());
                                }
                                objs.push(entry);
                            }
                        }
                    }
                    if obj_type == Some("credential") {
                        for key @ (issuer, subj, ct) in &st.credentials {
                            if subj == acct {
                                let mut entry = json!({
                                    "LedgerEntryType": "Credential",
                                    "Issuer": issuer,
                                    "Subject": subj,
                                    "CredentialType": ct,
                                });
                                if let Some(Some(exp)) = st.credential_expirations.get(key) {
                                    entry["Expiration"] = Value::from(*exp);
                                }
                                objs.push(entry);
                            }
                        }
                    }
                    if obj_type == Some("permissioned_domain") {
                        for (did, (owner, accepted)) in &st.permissioned_domains {
                            if owner == acct {
                                objs.push(json!({
                                    "LedgerEntryType": "PermissionedDomain",
                                    "Owner": owner,
                                    "index": did,
                                    "AcceptedCredentials": accepted,
                                }));
                            }
                        }
                    }
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "account_objects": objs
                        }
                    }))
                }
                "account_lines" => {
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mut lines = Vec::new();
                    for ((holder, issuer, cur), &milli) in &st.lines {
                        if holder == &acct {
                            let val_str = format_milli_units(milli).unwrap_or_else(|_| "0".into());
                            lines.push(json!({
                                "account": issuer,
                                "currency": cur,
                                "balance": val_str,
                                "limit": DEFAULT_TRUST_LINE_LIMIT
                            }));
                        } else if issuer == &acct {
                            let neg_str = if milli == 0 {
                                "0".to_string()
                            } else if milli > 0 {
                                format!(
                                    "-{}",
                                    format_milli_units(milli).unwrap_or_else(|_| "0".into())
                                )
                            } else {
                                format_milli_units(-milli).unwrap_or_else(|_| "0".into())
                            };
                            lines.push(json!({
                                "account": holder,
                                "currency": cur,
                                "balance": neg_str,
                                "limit": DEFAULT_TRUST_LINE_LIMIT
                            }));
                        }
                    }
                    if st.strict_accounts && lines.len() > 8 {
                        if params.get("marker").and_then(Value::as_str) == Some("page2") {
                            return Ok(json!({
                                "result": {
                                    "status": "success",
                                    "lines": lines[8..].to_vec()
                                }
                            }));
                        }
                        return Ok(json!({
                            "result": {
                                "status": "success",
                                "marker": "page2",
                                "lines": lines[..8].to_vec()
                            }
                        }));
                    }
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "lines": lines
                        }
                    }))
                }
                "tx" => {
                    let hash = params
                        .get("transaction")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match st.txs.get(hash) {
                        Some(rec) => Ok(json!({ "result": rec.clone() })),
                        None => Ok(json!({
                            "result": {
                                "status": "error",
                                "error": "txnNotFound"
                            }
                        })),
                    }
                }
                "submit" => {
                    if st.fail_submit_skip > 0 {
                        st.fail_submit_skip -= 1;
                    } else if st.fail_next_submits > 0 {
                        st.fail_next_submits -= 1;
                        return Err("simulated transient XRPL submit error".to_owned());
                    }
                    let blob = params
                        .get("tx_blob")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let raw_bytes = decode_hex(blob).map_err(|e| e.to_string())?;
                    let tx_hash = transaction_hash(&raw_bytes);
                    let decoded = decode(blob).map_err(|e| format!("decode: {e:?}"))?;
                    if st.testnet_mode {
                        if decoded.get("NetworkID").is_some() {
                            return Ok(json!({
                                "result": {
                                    "status": "success",
                                    "accepted": false,
                                    "engine_result": "telNETWORK_ID_MAKES_TX_NON_CANONICAL"
                                }
                            }));
                        }
                        st.ledger_seq += 1;
                        st.close_time += 4;
                        let seq_now = st.ledger_seq;
                        let ct_now = st.close_time;
                        st.ledger_history.insert(seq_now, ct_now);
                    }
                    let tx_type = decoded
                        .get("TransactionType")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if st.fail_credential_delete_transport && tx_type == "CredentialDelete" {
                        return Err("simulated CredentialDelete RPC transport failure".to_owned());
                    }
                    let outer_acct = decoded
                        .get("Account")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if tx_type == "Batch"
                        && let Some(signers) = decoded.get("BatchSigners").and_then(Value::as_array)
                    {
                        let outer_seq_val = decoded
                            .get("TicketSequence")
                            .and_then(Value::as_u64)
                            .filter(|&t| t > 0)
                            .or_else(|| decoded.get("Sequence").and_then(Value::as_u64))
                            .unwrap_or(0) as u32;
                        let flags_val =
                            decoded.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let mut inner_hashes = Vec::new();
                        if let Some(inners) =
                            decoded.get("RawTransactions").and_then(Value::as_array)
                        {
                            for wrapper in inners {
                                if let Some(inner) = wrapper.get("RawTransaction") {
                                    let inner_blob = xrpl::core::binarycodec::encode(inner)
                                        .map_err(|e| format!("inner encode: {e:?}"))?;
                                    let inner_bytes =
                                        decode_hex(&inner_blob).map_err(|e| e.to_string())?;
                                    inner_hashes.push(transaction_hash(&inner_bytes));
                                }
                            }
                        }
                        for entry in signers {
                            let bs = entry.get("BatchSigner").unwrap_or(entry);
                            let signer_acct = bs
                                .get("Account")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let spk = bs
                                .get("SigningPubKey")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let sig = bs
                                .get("TxnSignature")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let msg = league_standalone::client::encode_batch_v1_1_signing_bytes(
                                &outer_acct,
                                outer_seq_val,
                                flags_val,
                                &inner_hashes,
                                signer_acct,
                            )
                            .map_err(|e| e.to_string())?;
                            if !xrpl::core::keypairs::is_valid_message(&msg, sig, spk) {
                                return Ok(json!({
                                    "result": {
                                        "status": "error",
                                        "error": "invalidTransaction",
                                        "error_exception": "fails local checks: Invalid signature."
                                    }
                                }));
                            }
                        }
                    }
                    if st.strict_accounts {
                        if !st.funded_accounts.contains(&outer_acct) {
                            return Ok(json!({
                                "result": {
                                    "status": "success",
                                    "accepted": false,
                                    "engine_result": "terNO_ACCOUNT"
                                }
                            }));
                        }
                        let seq_opt = decoded.get("Sequence").and_then(Value::as_u64);
                        let ticket_opt = decoded.get("TicketSequence").and_then(Value::as_u64);
                        let (is_ticket, eff_seq) = if let Some(t) = ticket_opt {
                            let t_u32 = t as u32;
                            let has_ticket = st
                                .open_tickets
                                .get(&outer_acct)
                                .is_some_and(|list| list.contains(&t_u32));
                            if !has_ticket {
                                return Ok(json!({
                                    "result": {
                                        "status": "success",
                                        "accepted": false,
                                        "engine_result": "tefNO_TICKET"
                                    }
                                }));
                            }
                            if let Some(list) = st.open_tickets.get_mut(&outer_acct) {
                                list.retain(|&v| v != t_u32);
                            }
                            (true, t_u32)
                        } else {
                            let got = seq_opt.unwrap_or(0) as u32;
                            let expected =
                                st.open_seq.get(&outer_acct).copied().unwrap_or_else(|| {
                                    st.account_seq.get(&outer_acct).copied().unwrap_or(1)
                                });
                            if got != expected {
                                let code = if got > expected {
                                    "terPRE_SEQ"
                                } else {
                                    "tefPAST_SEQ"
                                };
                                return Ok(json!({
                                    "result": {
                                        "status": "success",
                                        "accepted": false,
                                        "engine_result": code
                                    }
                                }));
                            }
                            st.open_seq.insert(outer_acct.clone(), got + 1);
                            (false, got)
                        };
                        if tx_type == "TicketCreate" {
                            let count = decoded
                                .get("TicketCount")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u32;
                            let base = eff_seq + 1;
                            let list = st.open_tickets.entry(outer_acct.clone()).or_default();
                            for i in 0..count {
                                list.push(base + i);
                            }
                            st.open_seq.insert(outer_acct.clone(), base + count);
                        }
                        st.pending_open_txs
                            .push((outer_acct, is_ticket, eff_seq, tx_hash, decoded));
                        return Ok(json!({
                            "result": {
                                "status": "success",
                                "accepted": true,
                                "engine_result": "tesSUCCESS"
                            }
                        }));
                    }
                    if tx_type == "Batch" {
                        if let Some(t) = decoded.get("TicketSequence").and_then(Value::as_u64) {
                            if let Some(list) = st.tickets.get_mut(&outer_acct) {
                                list.retain(|&v| u64::from(v) != t);
                            }
                        } else if let Some(s) = decoded.get("Sequence").and_then(Value::as_u64)
                            && s > 0
                        {
                            st.account_seq.insert(outer_acct.clone(), s as u32 + 1);
                        }
                        if let Some(inners) =
                            decoded.get("RawTransactions").and_then(Value::as_array)
                        {
                            for wrapper in inners {
                                if let Some(inner) = wrapper.get("RawTransaction") {
                                    let inner_blob = xrpl::core::binarycodec::encode(inner)
                                        .map_err(|e| format!("inner encode: {e:?}"))?;
                                    let inner_bytes =
                                        decode_hex(&inner_blob).map_err(|e| e.to_string())?;
                                    let inner_hash = transaction_hash(&inner_bytes);
                                    let _ = Self::apply_single_tx(
                                        &mut st,
                                        inner,
                                        &inner_hash,
                                        Some(&tx_hash),
                                    );
                                }
                            }
                        }
                        let outer_record = json!({
                            "status": "success",
                            "validated": true,
                            "ledger_index": st.ledger_seq,
                            "tx_json": decoded,
                            "hash": tx_hash,
                            "meta": { "TransactionResult": "tesSUCCESS" }
                        });
                        st.txs.insert(tx_hash, outer_record);
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "accepted": true,
                                "engine_result": "tesSUCCESS"
                            }
                        }))
                    } else {
                        let (res, _) = Self::apply_single_tx(&mut st, &decoded, &tx_hash, None);
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "accepted": true,
                                "engine_result": res
                            }
                        }))
                    }
                }
                other => Err(format!("unexpected RPC {other}")),
            }
        }
    }

    fn quicknet_sig_for_round(round: u64) -> Vec<u8> {
        #[derive(Deserialize)]
        struct BeaconVec {
            round: u64,
            signature: String,
        }
        #[derive(Deserialize)]
        struct VectorFile {
            beacons: Vec<BeaconVec>,
        }
        let vf: VectorFile = serde_json::from_str(include_str!(
            "../../league-core/tests/vectors/drand_quicknet_vectors.json"
        ))
        .unwrap_or_else(|e| panic!("vectors: {e}"));
        let entry = vf
            .beacons
            .into_iter()
            .find(|b| b.round == round)
            .unwrap_or_else(|| panic!("missing round {round}"));
        hex::decode(entry.signature).unwrap_or_else(|e| panic!("hex: {e}"))
    }

    #[test]
    fn scripted_steward_runs_full_season_enforces_locks_memos_and_replays_zero_divergence() {
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())
            .unwrap_or_else(|e| panic!("client: {e}"));

        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let tid = TableId(77);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(tid, 4, 7, schedule)
                .unwrap_or_else(|e| panic!("spec: {e}"));
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }

        let mut steward = GameTableSteward::bootstrap(&client, spec, 7, deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        assert!(steward.steward_tickets_remaining() > 0);
        assert!(steward.seat_tickets_remaining(0) > 0);

        // Exercise #51 pre-commit drand rejection.
        let r1 = steward.current_window().expected_drand_round;
        let bad_sig = quicknet_sig_for_round(r1 - 1);
        assert!(matches!(
            steward.sweep_turn(r1 - 1, &bad_sig),
            Err(StewardError::BeaconNotPostCommit { .. })
        ));

        // Exercise ledger_went_backwards check.
        node.state.borrow_mut().ledger_seq = 5_000;
        let _ = steward.observe_validated_header();
        node.state.borrow_mut().rewind_next = true;
        assert!(matches!(
            steward.observe_validated_header(),
            Err(StewardError::LedgerRewind { .. })
        ));

        // Exercise Batch inner failure detection on ScriptedXrplNode.
        node.state.borrow_mut().force_batch_inner_fail = true;
        let s0_addr = steward
            .seat_account(0)
            .unwrap_or_else(|| panic!("seat 0"))
            .address()
            .to_string();
        let cred_code = asset_currency_code(AssetId::Cred).unwrap_or_else(|e| panic!("cred: {e}"));
        let bad_batch = submit_batch_all_or_nothing(
            &client,
            steward.steward_account(),
            vec![
                payment_iou_json(
                    steward.steward_account().address(),
                    &s0_addr,
                    steward.steward_account().address(),
                    &cred_code,
                    1_000,
                )
                .unwrap_or_else(|e| panic!("leg1: {e}")),
                payment_iou_json(
                    steward.steward_account().address(),
                    &s0_addr,
                    steward.steward_account().address(),
                    &cred_code,
                    1_000,
                )
                .unwrap_or_else(|e| panic!("leg2: {e}")),
            ],
            &[],
            None,
        );
        assert!(matches!(
            bad_batch,
            Err(StewardError::BatchInnerFailed { .. })
        ));
        node.state.borrow_mut().force_batch_inner_fail = false;

        // Play full 24..=32-turn season through close and offline replay check.
        for t in 1..=HARD_TURN_CAP {
            if steward.phase() != TurnPhase::TalkAndMarket {
                break;
            }
            if t == 1 {
                assert!(
                    steward
                        .submit_market_action(MarketAction::PostOffer {
                            seat: 0,
                            order: OfferProposal {
                                side: OfferSide::Buy,
                                good: AssetId::Raw(1),
                                amount: 2 * UNIT_SCALE,
                                price_per_unit_cred: 2 * UNIT_SCALE,
                                domain_id: None,
                                is_hybrid: false,
                            },
                        })
                        .is_ok()
                );
                assert!(
                    steward
                        .submit_market_action(MarketAction::CancelOffer {
                            seat: 0,
                            offer_id: 1,
                        })
                        .is_ok()
                );
                assert!(
                    steward
                        .submit_market_action(MarketAction::PostOffer {
                            seat: 1,
                            order: OfferProposal {
                                side: OfferSide::Buy,
                                good: AssetId::Raw(0),
                                amount: 2 * UNIT_SCALE,
                                price_per_unit_cred: 2 * UNIT_SCALE,
                                domain_id: None,
                                is_hybrid: false,
                            },
                        })
                        .is_ok()
                );
                let _ = steward
                    .advance_to_cancel_lock()
                    .unwrap_or_else(|e| panic!("lock: {e}"));
                assert!(steward.is_cancel_locked());
                assert!(matches!(
                    steward.submit_market_action(MarketAction::CancelOffer {
                        seat: 1,
                        offer_id: 2,
                    }),
                    Err(StewardError::CancelLocked { .. })
                ));
                assert!(
                    steward
                        .submit_market_action(MarketAction::TownImport {
                            seat: 0,
                            good: AssetId::Raw(1),
                            amount: UNIT_SCALE,
                        })
                        .is_ok()
                );
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateCheck {
                            seat: 0,
                            check: CheckProposal {
                                payee: 2,
                                asset: AssetId::Cred,
                                send_max: 2 * UNIT_SCALE,
                                deliver_min: 2 * UNIT_SCALE,
                                due_turn: 1,
                                expiration_turn: 3,
                            },
                        })
                        .is_ok()
                );
                let cond = compute_preimage_condition(&PreimageSecret([0x5Au8; 32]))
                    .unwrap_or_else(|e| panic!("cond: {e}"));
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateEscrow {
                            seat: 0,
                            escrow: EscrowProposal {
                                destination: 1,
                                asset: AssetId::Cred,
                                amount: 3 * UNIT_SCALE,
                                finish_after_turn: Some(1),
                                cancel_after_turn: 4,
                                condition_hash: Some(cond),
                                bond: None,
                            },
                        })
                        .is_ok()
                );
            }
            if t == 2 {
                assert!(
                    steward
                        .submit_market_action(MarketAction::StandForOffice {
                            seat: 0,
                            platform: CouncilPlatform {
                                proposed_tariffs_bps: vec![(0, (400, 0))],
                                cartel_admissions: vec![(1, 0), (1, 1)],
                                cartel_revocations: Vec::new(),
                            },
                        })
                        .is_ok()
                );
                // Bounced check (id 2): seat 2 draws 500 CRED (> balance) -> triggers CREDIT_BBB tier downgrade & CredentialDelete/Create.
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateCheck {
                            seat: 2,
                            check: CheckProposal {
                                payee: 0,
                                asset: AssetId::Cred,
                                send_max: 500 * UNIT_SCALE,
                                deliver_min: 500 * UNIT_SCALE,
                                due_turn: 2,
                                expiration_turn: 5,
                            },
                        })
                        .is_ok()
                );
                // Cancelled check (id 3).
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateCheck {
                            seat: 0,
                            check: CheckProposal {
                                payee: 1,
                                asset: AssetId::Cred,
                                send_max: UNIT_SCALE,
                                deliver_min: UNIT_SCALE,
                                due_turn: 2,
                                expiration_turn: 4,
                            },
                        })
                        .is_ok()
                );
                assert!(
                    steward
                        .submit_market_action(MarketAction::CancelCheck {
                            seat: 0,
                            check_id: 3,
                        })
                        .is_ok()
                );
                // Expiring native preimage escrow (id 2): left unfulfilled -> EscrowCancel in Turn 3 Sweep.
                let cond2 = compute_preimage_condition(&PreimageSecret([0x6Bu8; 32]))
                    .unwrap_or_else(|e| panic!("cond2: {e}"));
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateEscrow {
                            seat: 1,
                            escrow: EscrowProposal {
                                destination: 2,
                                asset: AssetId::Cred,
                                amount: 2 * UNIT_SCALE,
                                finish_after_turn: Some(2),
                                cancel_after_turn: 3,
                                condition_hash: Some(cond2),
                                bond: None,
                            },
                        })
                        .is_ok()
                );
                // Custody escrow without condition (id 3) -> exercises non-native custody escrow expiry path.
                assert!(
                    steward
                        .submit_market_action(MarketAction::CreateEscrow {
                            seat: 1,
                            escrow: EscrowProposal {
                                destination: 2,
                                asset: AssetId::Cred,
                                amount: UNIT_SCALE,
                                finish_after_turn: Some(2),
                                cancel_after_turn: 3,
                                condition_hash: None,
                                bond: None,
                            },
                        })
                        .is_ok()
                );
            }

            assert!(steward.advance_to_commit().is_ok());

            // Reject late commit past commit_close_ripple.
            let expired_close = steward.current_window().commit_close_ripple + 1;
            let bad_late = steward.ingest_commit_tx(
                &json!({
                    "hash": "LATE",
                    "Account": s0_addr,
                    "Memos": encode_commit_memos_json(CommitmentHash([0x11; 32]))
                }),
                expired_close,
            );
            assert!(matches!(
                bad_late,
                Err(StewardError::CommitWindowClosed { .. })
            ));

            let mut reveals = Vec::new();
            for s in 0..4u8 {
                if t == 3 && s == 3 {
                    continue;
                }
                let mut bundle = SealedOrderBundle::default();
                if t == 1 && s == 1 {
                    bundle.escrow_finishes.push(EscrowFinishUnlock {
                        escrow_id: 1,
                        preimage: Some(PreimageSecret([0x5Au8; 32])),
                    });
                }
                if t == 1 && s == 2 {
                    bundle.check_cashes.push(1);
                }
                if t == 2 && s == 0 {
                    bundle.converter_runs.push(ConverterRunOrder {
                        recipe_idx: 0,
                        runs: 1,
                    });
                    bundle.check_cashes.push(2);
                }
                if t == 3 && s == 1 {
                    // Seat 1 has no regent (`regent = None` for non-regent turns if configured)
                    // and turn 4/8 cartel elections + revocations below test credential churn.
                }
                if t == 4 {
                    bundle.council_vote = Some(CouncilVoteBallot {
                        trade_minister: 0,
                        cartel_chair: 0,
                    });
                }
                if t == 6 && s == 0 {
                    bundle.charter_bids.push(CharterBidOrder {
                        role: CharterRole::ClearinghouseBroker,
                        bid_cred: UNIT_SCALE,
                    });
                }
                let rev = OrderReveal {
                    bundle,
                    salt: RevealSalt([s.wrapping_add(t).max(1); 32]),
                };
                let ch = compute_order_commitment(tid, Turn(t), Seat(s), &rev)
                    .unwrap_or_else(|e| panic!("commit: {e}"));
                steward
                    .submit_seat_commit_via_xrpld(s, ch, [s.wrapping_add(t).max(1); 32])
                    .unwrap_or_else(|e| panic!("commit tx: {e}"));
                reveals.push((s, rev));
            }
            assert!(steward.advance_to_reveal().is_ok());
            for (s, rev) in reveals {
                steward
                    .submit_seat_reveal_via_xrpld(s, rev)
                    .unwrap_or_else(|e| panic!("reveal tx: {e}"));
            }
            if t == 3 {
                let (_, res) = steward
                    .exercise_regent_delegation_on_xrpld(3)
                    .unwrap_or_else(|e| panic!("delegate: {e}"));
                assert_eq!(res, "tesSUCCESS");
            }
            let round = steward.current_window().expected_drand_round;
            let sig = quicknet_sig_for_round(round);
            let summary = steward
                .sweep_turn(round, &sig)
                .unwrap_or_else(|e| panic!("sweep {t}: {e}"));
            if t == 3 {
                // Cancel expired custody/native escrows on Turn 4 if still open, plus Pledge on Turn 4.
            }
            if summary.public_receipt.season_closed {
                break;
            }
        }

        let report = steward
            .finalize_and_verify_replay()
            .unwrap_or_else(|e| panic!("finalize: {e}"));
        assert_eq!(report.scoreboard, report.replay_scoreboard);
        assert_eq!(report.total_post_lock_cancel_refusals, 1);
    }

    #[test]
    fn bootstrap_guards_accessors_single_leg_reconcile_and_ai_takeover_work() {
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())
            .unwrap_or_else(|e| panic!("client: {e}"));
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (mut eval_spec, eval_deal) =
            TableSpec::standard_chiral_ring_with_mandates(TableId(88), 4, 9)
                .unwrap_or_else(|e| panic!("eval spec: {e}"));
        assert!(
            GameTableSteward::bootstrap(&client, eval_spec.clone(), 9, eval_deal.clone()).is_err()
        );

        let (mut game_spec, game_deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(89), 4, 9, schedule)
                .unwrap_or_else(|e| panic!("game spec: {e}"));
        assert!(
            GameTableSteward::bootstrap_with_ripple_turn_span(
                &client,
                game_spec.clone(),
                9,
                game_deal.clone(),
                10,
            )
            .is_err()
        );
        game_spec.drand_schedule = None;
        eval_spec.mode = TableMode::Game;
        assert!(
            GameTableSteward::bootstrap(&client, game_spec.clone(), 9, game_deal.clone()).is_err()
        );

        game_spec.drand_schedule = Some(schedule);
        // Single-seat initial_cred exercises single-leg bootstrap mint; keep positive default raw_yield_per_turn.
        game_spec.seats[2].regent = None;
        for s in &mut game_spec.seats {
            s.initial_cred = 0;
        }
        game_spec.seats[0].initial_cred = 50 * UNIT_SCALE;

        let mut steward = GameTableSteward::bootstrap(&client, game_spec, 9, game_deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        let _ = steward.client();
        assert_eq!(steward.turn(), 1);
        assert!(steward.authority_flags() != 0);
        assert!(!steward.table_domain_id().is_empty());
        assert!(steward.regent_account(2).is_none());
        assert!(steward.regent_account(0).is_some());
        assert_eq!(steward.firewall().dropped_log().len(), 0);
        let _ = steward.firewall_mut();
        assert!(steward.read_seat_balances_milli(99).is_err());
        assert!(steward.finalize_and_verify_replay().is_err());
        assert!(steward.exercise_regent_delegation_on_xrpld(2).is_err());

        // Exercise all three empty/single-leg reconcile_balances_via_batch() paths directly.
        assert_eq!(
            steward
                .reconcile_balances_via_batch()
                .unwrap_or_else(|e| panic!("empty reconcile: {e}")),
            (Vec::new(), 0)
        );
        let s0_addr = steward
            .seat_account(0)
            .unwrap_or_else(|| panic!("seat 0"))
            .address()
            .to_string();
        let st_addr = steward.steward_account().address().to_string();
        let cred_code = asset_currency_code(AssetId::Cred).unwrap_or_else(|e| panic!("{e}"));
        if let Some(bal) = node.state.borrow_mut().lines.get_mut(&(
            s0_addr.clone(),
            st_addr.clone(),
            cred_code.clone(),
        )) {
            *bal += 100;
        }
        assert!(steward.reconcile_balances_via_batch().is_ok());
        if let Some(bal) = node.state.borrow_mut().lines.get_mut(&(
            s0_addr.clone(),
            st_addr.clone(),
            cred_code.clone(),
        )) {
            *bal -= 100;
        }
        assert!(steward.reconcile_balances_via_batch().is_ok());

        // Turn 1: RecordIntentPledge + custody escrow (id 1) + native preimage escrow (id 2), both expiring Turn 2.
        let pledge = league_core::IntentPledge {
            pledge_id: 1,
            promisor: 0,
            counterparty: 1,
            target: league_core::IntentTarget::VoteForSeat {
                office_turn: 4,
                candidate: 0,
            },
            honor_weight: 2,
            memo_digest: [0x22; 32],
        };
        assert!(
            steward
                .submit_market_action(MarketAction::RecordIntentPledge { seat: 0, pledge })
                .is_ok()
        );
        assert!(
            steward
                .submit_market_action(MarketAction::CreateEscrow {
                    seat: 0,
                    escrow: EscrowProposal {
                        destination: 1,
                        asset: AssetId::Cred,
                        amount: UNIT_SCALE,
                        finish_after_turn: Some(1),
                        cancel_after_turn: 2,
                        condition_hash: None,
                        bond: None,
                    },
                })
                .is_ok()
        );
        let cond_native = compute_preimage_condition(&PreimageSecret([0x7Cu8; 32]))
            .unwrap_or_else(|e| panic!("cond: {e}"));
        assert!(
            steward
                .submit_market_action(MarketAction::CreateEscrow {
                    seat: 0,
                    escrow: EscrowProposal {
                        destination: 1,
                        asset: AssetId::Cred,
                        amount: UNIT_SCALE,
                        finish_after_turn: Some(1),
                        cancel_after_turn: 2,
                        condition_hash: Some(cond_native),
                        bond: None,
                    },
                })
                .is_ok()
        );
        assert!(
            steward
                .submit_market_action(MarketAction::StandForOffice {
                    seat: 1,
                    platform: CouncilPlatform {
                        proposed_tariffs_bps: Vec::new(),
                        cartel_admissions: vec![(1, 0), (1, 1)],
                        cartel_revocations: Vec::new(),
                    },
                })
                .is_ok()
        );

        // Run turns 1..=8: Seat 2 misses trigger AI takeover; Turn 2 cancels both expired escrows;
        // Turn 5 updates platform to revoke Seat 1; Turn 6 awards CustomsInspector + OracleAuditor;
        // Turn 8 enacts cartel_revocations.
        for t in 1..=8_u8 {
            if t == 2 {
                assert!(
                    steward
                        .submit_market_action(MarketAction::CancelExpiredEscrow {
                            seat: 0,
                            escrow_id: 1,
                        })
                        .is_ok()
                );
                assert!(
                    steward
                        .submit_market_action(MarketAction::CancelExpiredEscrow {
                            seat: 0,
                            escrow_id: 2,
                        })
                        .is_ok()
                );
            }
            if t == 5 {
                assert!(
                    steward
                        .submit_market_action(MarketAction::StandForOffice {
                            seat: 1,
                            platform: CouncilPlatform {
                                proposed_tariffs_bps: Vec::new(),
                                cartel_admissions: Vec::new(),
                                cartel_revocations: vec![(1, 1)],
                            },
                        })
                        .is_ok()
                );
            }
            assert!(steward.advance_to_commit().is_ok());
            let mut revs = Vec::new();
            for s in 0..4_u8 {
                if s == 2 && t <= 4 {
                    continue;
                }
                let mut b = SealedOrderBundle::default();
                if t == 4 || t == 8 {
                    b.council_vote = Some(CouncilVoteBallot {
                        trade_minister: 0,
                        cartel_chair: 1,
                    });
                }
                if t == 6 && s == 0 {
                    b.charter_bids.push(CharterBidOrder {
                        role: CharterRole::CustomsInspector,
                        bid_cred: UNIT_SCALE,
                    });
                    b.charter_bids.push(CharterBidOrder {
                        role: CharterRole::OracleAuditor,
                        bid_cred: UNIT_SCALE,
                    });
                }
                let rev = OrderReveal {
                    bundle: b,
                    salt: RevealSalt([s.wrapping_add(t).max(1); 32]),
                };
                let ch = compute_order_commitment(TableId(89), Turn(t), Seat(s), &rev)
                    .unwrap_or_else(|e| panic!("ch: {e}"));
                steward
                    .submit_seat_commit_via_xrpld(s, ch, [s.wrapping_add(t).max(1); 32])
                    .unwrap_or_else(|e| panic!("commit: {e}"));
                revs.push((s, rev));
            }
            assert!(steward.advance_to_reveal().is_ok());
            for (s, rev) in revs {
                steward
                    .submit_seat_reveal_via_xrpld(s, rev)
                    .unwrap_or_else(|e| panic!("rev: {e}"));
            }
            let r = steward.current_window().expected_drand_round;
            let sig = quicknet_sig_for_round(r);
            let _ = steward
                .sweep_turn(r, &sig)
                .unwrap_or_else(|e| panic!("sweep {t}: {e}"));
        }

        // Inject synthetic line shortfall to exercise BalanceDivergence and InsufficientLineForClawback.
        if let Some(bal) = node
            .state
            .borrow_mut()
            .lines
            .get_mut(&(s0_addr, st_addr, cred_code))
        {
            *bal = 0;
        }
        assert!(matches!(
            steward.assert_account_lines_parity(),
            Err(StewardError::BalanceDivergence { .. })
        ));
        assert!(matches!(
            steward.submit_market_action(MarketAction::PostOffer {
                seat: 0,
                order: OfferProposal {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(1),
                    amount: UNIT_SCALE,
                    price_per_unit_cred: UNIT_SCALE,
                    domain_id: None,
                    is_hybrid: false,
                },
            }),
            Err(StewardError::InsufficientLineForClawback { .. })
        ));
    }

    #[test]
    fn submit_seat_commit_via_xrpld_looks_up_tx_hash_directly_not_account_tx() {
        use std::rc::Rc;
        struct InterceptAccountTxTransport {
            inner: ScriptedXrplNode,
            account_tx_calls: Rc<RefCell<usize>>,
            tx_lookup_hashes: Rc<RefCell<Vec<String>>>,
            force_unvalidated_tx: Rc<RefCell<Option<usize>>>,
        }

        impl Transport for InterceptAccountTxTransport {
            fn post(&self, url: &str, body: &Value) -> Result<Value, String> {
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if method == "account_tx" {
                    *self.account_tx_calls.borrow_mut() += 1;
                    return Err("unexpected account_tx".into());
                }
                if method == "tx" {
                    let h = body
                        .get("params")
                        .and_then(|p| p.get(0))
                        .and_then(|p| p.get("transaction"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.tx_lookup_hashes.borrow_mut().push(h);
                    let mut reply = self.inner.post(url, body)?;
                    if let Some(after) = *self.force_unvalidated_tx.borrow()
                        && self.tx_lookup_hashes.borrow().len() > after
                        && let Some(res) = reply.get_mut("result").and_then(Value::as_object_mut)
                    {
                        res.insert("validated".to_string(), Value::Bool(false));
                    }
                    return Ok(reply);
                }
                self.inner.post(url, body)
            }
        }

        let account_tx_calls = Rc::new(RefCell::new(0));
        let tx_lookup_hashes = Rc::new(RefCell::new(Vec::new()));
        let force_unvalidated_tx = Rc::new(RefCell::new(None));
        let transport = InterceptAccountTxTransport {
            inner: ScriptedXrplNode::new(),
            account_tx_calls: Rc::clone(&account_tx_calls),
            tx_lookup_hashes: Rc::clone(&tx_lookup_hashes),
            force_unvalidated_tx: Rc::clone(&force_unvalidated_tx),
        };
        let client = StandAlone::with_transport("http://127.0.0.1:5005", transport)
            .unwrap_or_else(|e| panic!("connect: {e}"));
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(91), 4, 11, schedule)
                .unwrap_or_else(|e| panic!("spec: {e}"));
        let mut steward = GameTableSteward::bootstrap(&client, spec, 11, deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        steward
            .advance_to_commit()
            .unwrap_or_else(|e| panic!("commit phase: {e}"));

        let rev = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x33u8; 32]),
        };
        let ch = compute_order_commitment(TableId(91), Turn(1), Seat(0), &rev)
            .unwrap_or_else(|e| panic!("ch: {e}"));
        let verified = steward
            .submit_seat_commit_via_xrpld(0, ch, [0x44u8; 32])
            .unwrap_or_else(|e| panic!("direct tx lookup commit failed: {e}"));
        assert_eq!(verified.seat, 0);
        assert_eq!(verified.commitment, ch);
        assert_eq!(*account_tx_calls.borrow(), 0);
        assert!(
            tx_lookup_hashes
                .borrow()
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&verified.tx_hash))
        );

        let after_count = tx_lookup_hashes.borrow().len() + 1;
        *force_unvalidated_tx.borrow_mut() = Some(after_count);
        let ch1 = compute_order_commitment(TableId(91), Turn(1), Seat(1), &rev)
            .unwrap_or_else(|e| panic!("ch1: {e}"));
        let err = steward.submit_seat_commit_via_xrpld(1, ch1, [0x55u8; 32]);
        assert!(matches!(err, Err(StewardError::Protocol(_))));
    }

    fn drive_phoenix_test_turn<C: StewardLedgerClient>(
        steward: &mut GameTableSteward<'_, C>,
        table_id: TableId,
        t: u8,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if steward.phase() != TurnPhase::TalkAndMarket {
            return Ok(true);
        }
        if t == 1 {
            steward.submit_market_action(MarketAction::PostOffer {
                seat: 0,
                order: OfferProposal {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(1),
                    amount: 2 * UNIT_SCALE,
                    price_per_unit_cred: 2 * UNIT_SCALE,
                    domain_id: None,
                    is_hybrid: false,
                },
            })?;
            steward.submit_market_action(MarketAction::CancelOffer {
                seat: 0,
                offer_id: 1,
            })?;
            steward.submit_market_action(MarketAction::TownImport {
                seat: 0,
                good: AssetId::Raw(1),
                amount: UNIT_SCALE,
            })?;
            steward.submit_market_action(MarketAction::CreateCheck {
                seat: 0,
                check: CheckProposal {
                    payee: 2,
                    asset: AssetId::Cred,
                    send_max: 2 * UNIT_SCALE,
                    deliver_min: 2 * UNIT_SCALE,
                    due_turn: 1,
                    expiration_turn: 3,
                },
            })?;
            let cond = compute_preimage_condition(&PreimageSecret([0x5Au8; 32]))?;
            steward.submit_market_action(MarketAction::CreateEscrow {
                seat: 0,
                escrow: EscrowProposal {
                    destination: 1,
                    asset: AssetId::Cred,
                    amount: 3 * UNIT_SCALE,
                    finish_after_turn: Some(1),
                    cancel_after_turn: 4,
                    condition_hash: Some(cond),
                    bond: None,
                },
            })?;
        }
        if t == 2 {
            steward.submit_market_action(MarketAction::StandForOffice {
                seat: 0,
                platform: CouncilPlatform {
                    proposed_tariffs_bps: vec![(0, (400, 0))],
                    cartel_admissions: vec![(1, 0), (1, 1)],
                    cartel_revocations: Vec::new(),
                },
            })?;
            steward.submit_market_action(MarketAction::StandForOffice {
                seat: 1,
                platform: CouncilPlatform {
                    proposed_tariffs_bps: Vec::new(),
                    cartel_admissions: vec![(1, 0), (1, 1), (1, 2)],
                    cartel_revocations: Vec::new(),
                },
            })?;
            steward.submit_market_action(MarketAction::CreateCheck {
                seat: 2,
                check: CheckProposal {
                    payee: 0,
                    asset: AssetId::Cred,
                    send_max: 500 * UNIT_SCALE,
                    deliver_min: 500 * UNIT_SCALE,
                    due_turn: 2,
                    expiration_turn: 5,
                },
            })?;
        }
        if t == 14 {
            // Open native Check (id 3) and native PREIMAGE-SHA-256 TokenEscrow (id 2) spanning
            // the Turn-15 wipe so Wave 3 must re-create and remap both before Turn 16 Sweep!
            steward.submit_market_action(MarketAction::CreateCheck {
                seat: 0,
                check: CheckProposal {
                    payee: 2,
                    asset: AssetId::Cred,
                    send_max: 4 * UNIT_SCALE,
                    deliver_min: 4 * UNIT_SCALE,
                    due_turn: 16,
                    expiration_turn: 19,
                },
            })?;
            let cond14 = compute_preimage_condition(&PreimageSecret([0x9Du8; 32]))?;
            steward.submit_market_action(MarketAction::CreateEscrow {
                seat: 0,
                escrow: EscrowProposal {
                    destination: 1,
                    asset: AssetId::Cred,
                    amount: 5 * UNIT_SCALE,
                    finish_after_turn: Some(16),
                    cancel_after_turn: 19,
                    condition_hash: Some(cond14),
                    bond: None,
                },
            })?;
        }

        steward.advance_to_commit()?;
        let mut reveals = Vec::new();
        for s in 0..4_u8 {
            if t == 16 && s == 3 {
                continue;
            }
            let mut bundle = SealedOrderBundle::default();
            if t == 1 && s == 1 {
                bundle.escrow_finishes.push(EscrowFinishUnlock {
                    escrow_id: 1,
                    preimage: Some(PreimageSecret([0x5Au8; 32])),
                });
            }
            if t == 1 && s == 2 {
                bundle.check_cashes.push(1);
            }
            if (t == 2 || t == 14) && s == 0 {
                bundle.converter_runs.push(ConverterRunOrder {
                    recipe_idx: 0,
                    runs: 1,
                });
                if t == 2 {
                    bundle.check_cashes.push(2);
                }
            }
            if t == 4 {
                bundle.council_vote = Some(CouncilVoteBallot {
                    trade_minister: 0,
                    cartel_chair: 1,
                });
            }
            if (t == 6 || t == 12) && s == 0 {
                bundle.charter_bids.push(CharterBidOrder {
                    role: CharterRole::ClearinghouseBroker,
                    bid_cred: UNIT_SCALE,
                });
            }
            if t == 16 && s == 1 {
                bundle.escrow_finishes.push(EscrowFinishUnlock {
                    escrow_id: 2,
                    preimage: Some(PreimageSecret([0x9Du8; 32])),
                });
            }
            if t == 16 && s == 2 {
                bundle.check_cashes.push(3);
            }
            let rev = OrderReveal {
                bundle,
                salt: RevealSalt([s.wrapping_add(t).max(1); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(t), Seat(s), &rev)?;
            steward.submit_seat_commit_via_xrpld(s, ch, [s.wrapping_add(t).max(1); 32])?;
            reveals.push((s, rev));
        }

        steward.advance_to_reveal()?;
        for (s, rev) in reveals {
            steward.submit_seat_reveal_via_xrpld(s, rev)?;
        }
        if t == 16 {
            let (_, res) = steward.exercise_regent_delegation_on_xrpld(3)?;
            assert_eq!(res, "tesSUCCESS");
        }
        let round = steward.current_window().expected_drand_round;
        let sig = quicknet_sig_for_round(round);
        let summary = steward.sweep_turn(round, &sig)?;
        Ok(summary.public_receipt.season_closed)
    }

    #[test]
    fn scripted_turn15_wipe_and_three_wave_phoenix_rehydrates_zero_divergence()
    -> Result<(), Box<dyn std::error::Error>> {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(515);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 7, schedule)?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }

        // 1. Unwiped control season.
        let ctrl_node = ScriptedXrplNode::new();
        let ctrl_client = StandAlone::with_transport("http://127.0.0.1:5005", ctrl_node)?;
        let mut ctrl = GameTableSteward::bootstrap(&ctrl_client, spec.clone(), 7, deal.clone())?;
        for t in 1..=HARD_TURN_CAP {
            if drive_phoenix_test_turn(&mut ctrl, table_id, t)? {
                break;
            }
        }
        let ctrl_digests = ctrl.live_state_digests().to_vec();
        let ctrl_report = ctrl.finalize_and_verify_replay()?;

        // 2. Wiped season: play Turns 1..=15, serialize ArchivistMirror, wipe node to fresh
        // genesis, reconnect, rehydrate in <= 3 closes, play Turns 16..=Close.
        let wipe_node = ScriptedXrplNode::new();
        let wipe_client = StandAlone::with_transport("http://127.0.0.1:5005", wipe_node.clone())?;
        let mut pre = GameTableSteward::bootstrap(&wipe_client, spec, 7, deal)?;
        assert!(pre.rehydrate_if_wiped()?.is_none());

        for t in 1..=15_u8 {
            let closed = drive_phoenix_test_turn(&mut pre, table_id, t)?;
            assert!(!closed, "season unexpectedly closed at turn {t}");
        }
        assert_eq!(pre.turn(), 16);

        let archivist_bytes = pre.archivist().to_json_bytes()?;
        let keyring = pre.keyring_clone()?;
        let disconnected = pre.into_disconnected();
        let (_, _, reserve_pool, prev_ledger, _) = disconnected.into_parts();

        wipe_node.wipe_to_fresh_genesis();
        let post_client = StandAlone::with_transport("http://127.0.0.1:5005", wipe_node)?;
        let mut post = GameTableSteward::from_archivist_bytes(
            &post_client,
            &archivist_bytes,
            keyring,
            reserve_pool,
            prev_ledger,
        )?;
        let _ = post.reserve_pool();
        let _ = post.reserve_pool_mut();

        let phoenix = post
            .rehydrate_if_wiped()?
            .ok_or("expected WipeSignal on wiped node")?;
        assert_eq!(phoenix.wipe_code, "WIPE_AUTHORITY_MISSING");
        assert!(phoenix.phoenix.ledger_closes_used <= 3);
        assert_eq!(phoenix.phoenix.remapped_escrow_sequences.len(), 1);
        assert_eq!(phoenix.phoenix.remapped_check_ids.len(), 1);

        for t in 16..=HARD_TURN_CAP {
            if drive_phoenix_test_turn(&mut post, table_id, t)? {
                break;
            }
        }
        let post_digests = post.live_state_digests().to_vec();
        let post_report = post.finalize_and_verify_replay()?;

        assert_eq!(post_digests, ctrl_digests);
        assert_eq!(post_report.scoreboard, ctrl_report.scoreboard);
        assert_eq!(post_report.scoreboard, post_report.replay_scoreboard);
        assert_eq!(
            post_report.drand_auth_status,
            DrandBeaconAuthStatus::Authenticated
        );
        Ok(())
    }

    #[test]
    fn scripted_mid_commit_wipe_and_disconnected_steward_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(516);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 7, schedule)?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }

        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())?;
        let mut pre = GameTableSteward::bootstrap(&client, spec, 7, deal)?;

        // Exercise CancelLockEngaged + post-lock MarketActionRejected archiving, plus
        // mid-Commit 1-drop escrow tracking before a wipe.
        pre.submit_market_action(MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(1),
                amount: UNIT_SCALE,
                price_per_unit_cred: 2 * UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        })?;
        let _ = pre.advance_to_cancel_lock()?;
        assert!(matches!(
            pre.submit_market_action(MarketAction::CancelOffer {
                seat: 0,
                offer_id: 1,
            }),
            Err(StewardError::CancelLocked { .. })
        ));

        pre.advance_to_commit()?;
        let rev0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([1; 32]),
        };
        let ch0 = compute_order_commitment(table_id, Turn(1), Seat(0), &rev0)?;
        pre.submit_seat_commit_via_xrpld(0, ch0, [1; 32])?;

        let keyring = pre.keyring_clone()?;
        let dbg_ring = format!("{keyring:?}");
        assert!(dbg_ring.contains("<redacted>"));
        assert!(!dbg_ring.contains("sEd"));

        let arch_bytes = pre.archivist().to_json_bytes()?;

        let mut disconnected = pre.into_disconnected();
        assert!(!disconnected.archivist().is_empty());
        assert!(!disconnected.archivist_mut().is_empty());
        assert!(
            disconnected.reserve_pool().available_drops > 0
                || disconnected.reserve_pool().allocated_drops > 0
        );
        assert!(disconnected.last_observed_ledger() > 0);

        // Keyring validation error paths on from_archivist_bytes.
        let mut wrong_count_ring = keyring.try_clone()?;
        wrong_count_ring.seat_accounts.pop();
        assert!(matches!(
            GameTableSteward::from_archivist_bytes(
                &client,
                &arch_bytes,
                wrong_count_ring,
                disconnected.reserve_pool().clone(),
                disconnected.last_observed_ledger(),
            ),
            Err(StewardError::ArchivistIntegrity(_))
        ));

        let mut wrong_steward_ring = keyring.try_clone()?;
        wrong_steward_ring.steward_account = StandAloneAccount::generate_ed25519()?;
        assert!(matches!(
            GameTableSteward::from_archivist_bytes(
                &client,
                &arch_bytes,
                wrong_steward_ring,
                disconnected.reserve_pool().clone(),
                disconnected.last_observed_ledger(),
            ),
            Err(StewardError::ArchivistIntegrity(_))
        ));

        let mut wrong_seat_ring = keyring.try_clone()?;
        wrong_seat_ring.seat_accounts[1] = StandAloneAccount::generate_ed25519()?;
        assert!(matches!(
            GameTableSteward::from_archivist_bytes(
                &client,
                &arch_bytes,
                wrong_seat_ring,
                disconnected.reserve_pool().clone(),
                disconnected.last_observed_ledger(),
            ),
            Err(StewardError::ArchivistIntegrity(_))
        ));

        // Wipe mid-Commit, reconnect via DisconnectedSteward::reconnect, rehydrate in <= 3 closes,
        // submit remaining commits + reveals (finishing remapped seat-0 1-drop commit escrow), sweep Turn 1.
        node.wipe_to_fresh_genesis();
        let post_client = StandAlone::with_transport("http://127.0.0.1:5005", node)?;
        let mut post = disconnected.reconnect(&post_client)?;
        let phoenix = post.rehydrate_if_wiped()?.ok_or("expected wipe report")?;
        assert!(phoenix.phoenix.ledger_closes_used <= 3);
        assert_eq!(phoenix.phoenix.remapped_commit_sequences.len(), 1);
        assert!(phoenix.phoenix.remapped_commit_sequences.contains_key(&0));

        // Folding PhoenixRehydrated via materialize() succeeds.
        let mat_after = post.archivist().materialize()?;
        assert_eq!(
            mat_after.active_commit_escrows.get(&0).map(|c| c.sequence),
            phoenix.phoenix.remapped_commit_sequences.get(&0).copied()
        );

        let mut rem_revs = Vec::new();
        for s in 1..4_u8 {
            let rev = OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([s + 1; 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(1), Seat(s), &rev)?;
            post.submit_seat_commit_via_xrpld(s, ch, [s + 1; 32])?;
            rem_revs.push((s, rev));
        }

        post.advance_to_reveal()?;
        post.submit_seat_reveal_via_xrpld(0, rev0)?;
        for (s, rev) in rem_revs {
            post.submit_seat_reveal_via_xrpld(s, rev)?;
        }
        let round = post.current_window().expected_drand_round;
        let sig = quicknet_sig_for_round(round);
        assert!(post.sweep_turn(round, &sig).is_ok());
        Ok(())
    }

    #[test]
    fn steward_contract_cancellations_firewall_and_parity_error_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(517);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 7, schedule)?;
        spec.seats[1].regent = None;
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())?;
        let mut steward = GameTableSteward::bootstrap(&client, spec, 7, deal)?;

        // Premature finalize + invalid regent delegation errors.
        assert!(steward.finalize_and_verify_replay().is_err());
        assert!(steward.exercise_regent_delegation_on_xrpld(99).is_err());
        assert!(steward.exercise_regent_delegation_on_xrpld(1).is_err());

        // Turn 1: CreateCheck + CancelCheck, plus custody CreateEscrow (Raw) & native CreateEscrow (Cred).
        steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: 2 * UNIT_SCALE,
                deliver_min: 2 * UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        steward.submit_market_action(MarketAction::CancelCheck {
            seat: 0,
            check_id: 1,
        })?;
        steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 1,
                asset: AssetId::Cred,
                amount: UNIT_SCALE,
                finish_after_turn: Some(1),
                cancel_after_turn: 2,
                condition_hash: None,
                bond: None,
            },
        })?;
        let cond2 = compute_preimage_condition(&PreimageSecret([0x77u8; 32]))?;
        steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 1,
                asset: AssetId::Cred,
                amount: UNIT_SCALE,
                finish_after_turn: Some(1),
                cancel_after_turn: 2,
                condition_hash: Some(cond2),
                bond: None,
            },
        })?;

        // Check firewall rejection & CommitWindowClosed branch via ingest_commit_tx.
        steward.advance_to_commit()?;
        assert!(matches!(
            steward.ingest_commit_tx(
                &json!({ "Account": "rOutsiderNotSeated", "hash": "AA".repeat(32) }),
                100,
            ),
            Err(StewardError::FirewallDropped(_))
        ));
        let rev0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([9; 32]),
        };
        let ch0 = compute_order_commitment(table_id, Turn(1), Seat(0), &rev0)?;
        let late_tx = json!({
            "Account": steward.seat_account(0).ok_or("seat 0")?.address(),
            "TransactionType": "EscrowCreate",
            "hash": "BB".repeat(32),
            "Memos": encode_commit_memos_json(ch0)
        });
        assert!(matches!(
            steward.ingest_commit_tx(&late_tx, u64::MAX / 2),
            Err(StewardError::CommitWindowClosed { .. })
        ));
        steward.advance_to_reveal()?;
        let r1 = steward.current_window().expected_drand_round;
        let s1 = quicknet_sig_for_round(r1);
        steward.sweep_turn(r1, &s1)?;

        // Turn 2: both escrows have cancel_after_turn=2; cancel custody escrow (1) and native escrow (2).
        steward.submit_market_action(MarketAction::CancelExpiredEscrow {
            seat: 0,
            escrow_id: 1,
        })?;
        steward.submit_market_action(MarketAction::CancelExpiredEscrow {
            seat: 0,
            escrow_id: 2,
        })?;

        // Exercise remaining BalanceDivergence branches (raw, refined, steward-only currency).
        let s0_addr = steward
            .seat_account(0)
            .ok_or("seat 0")?
            .address()
            .to_string();
        let st_addr = steward.steward_account().address().to_string();
        let raw_code = asset_currency_code(AssetId::Raw(0))?;
        let ref_code = asset_currency_code(AssetId::Refined(0))?;

        let key_raw = (s0_addr.clone(), st_addr.clone(), raw_code.clone());
        let orig_raw = node
            .state
            .borrow()
            .lines
            .get(&key_raw)
            .copied()
            .unwrap_or(0);
        node.state
            .borrow_mut()
            .lines
            .insert(key_raw.clone(), orig_raw + 1);
        assert!(matches!(
            steward.assert_account_lines_parity(),
            Err(StewardError::BalanceDivergence { .. })
        ));
        node.state.borrow_mut().lines.insert(key_raw, orig_raw);

        let key_ref = (s0_addr, st_addr.clone(), ref_code);
        let orig_ref = node
            .state
            .borrow()
            .lines
            .get(&key_ref)
            .copied()
            .unwrap_or(0);
        node.state
            .borrow_mut()
            .lines
            .insert(key_ref.clone(), orig_ref + 1);
        assert!(matches!(
            steward.assert_account_lines_parity(),
            Err(StewardError::BalanceDivergence { .. })
        ));
        node.state.borrow_mut().lines.insert(key_ref, orig_ref);

        // Non-seat peer line on Steward for a table currency hits steward conservation check.
        node.state
            .borrow_mut()
            .lines
            .insert(("rBogusPeer".into(), st_addr, raw_code), 5_000);
        assert!(matches!(
            steward.assert_account_lines_parity(),
            Err(StewardError::BalanceDivergence { .. })
        ));
        Ok(())
    }

    #[test]
    fn scripted_phoenix_edge_variants_checks_and_strict_seq_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };

        // Part A: 6-seat table (2 OracleSet docs) + 1 native Check (hits 1-check pair + extra oracle).
        let (spec6, deal6) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(919), 6, 7, schedule)?;
        let node6 = ScriptedXrplNode::new();
        let client6 = StandAlone::with_transport("http://127.0.0.1:5005", node6.clone())?;
        let mut pre6 = GameTableSteward::bootstrap(&client6, spec6, 7, deal6)?;
        pre6.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: UNIT_SCALE,
                deliver_min: UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        let disc6 = pre6.into_disconnected();
        node6.wipe_to_fresh_genesis();
        let post_client6 = StandAlone::with_transport("http://127.0.0.1:5005", node6)?;
        let mut post6 = disc6.reconnect(&post_client6)?;
        let phx6 = post6
            .rehydrate_if_wiped()?
            .ok_or("expected wipe report 6")?;
        assert_eq!(phx6.phoenix.remapped_check_ids.len(), 1);
        assert!(phx6.phoenix.ledger_closes_used <= 3);

        // Part B: 4-seat table + 2 native Checks from distinct drawers (hits >=2 check Batch arm).
        let (spec4, deal4) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(920), 4, 7, schedule)?;
        let node4 = ScriptedXrplNode::new();
        let client4 = StandAlone::with_transport("http://127.0.0.1:5005", node4.clone())?;
        let mut pre4 = GameTableSteward::bootstrap(&client4, spec4, 7, deal4)?;
        pre4.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: UNIT_SCALE,
                deliver_min: UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        pre4.submit_market_action(MarketAction::CreateCheck {
            seat: 1,
            check: CheckProposal {
                payee: 2,
                asset: AssetId::Cred,
                send_max: UNIT_SCALE,
                deliver_min: UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        let disc4 = pre4.into_disconnected();
        node4.wipe_to_fresh_genesis();
        let post_client4 = StandAlone::with_transport("http://127.0.0.1:5005", node4)?;
        let mut post4 = disc4.reconnect(&post_client4)?;
        let phx4 = post4
            .rehydrate_if_wiped()?
            .ok_or("expected wipe report 4")?;
        assert_eq!(phx4.phoenix.remapped_check_ids.len(), 2);
        assert!(phx4.phoenix.ledger_closes_used <= 3);

        // Part C: strict_accounts sequence guards reject skipped or stale sequences.
        let genesis = StandAloneAccount::genesis()?;
        let cur_seq = post_client4.account_sequence(genesis.address())?;
        let s0_addr = post4.seat_account(0).ok_or("seat 0")?.address().to_string();
        assert!(
            crate::codec::queue_raw_json_tx(
                &post_client4,
                &genesis,
                json!({
                    "TransactionType": "Payment",
                    "Account": genesis.address(),
                    "Destination": s0_addr,
                    "Amount": "1000000"
                }),
                None,
                crate::codec::SeqOrTicket::Sequence(cur_seq + 5),
                200,
            )
            .is_err()
        );
        assert!(
            crate::codec::queue_raw_json_tx(
                &post_client4,
                &genesis,
                json!({
                    "TransactionType": "Payment",
                    "Account": genesis.address(),
                    "Destination": s0_addr,
                    "Amount": "1000000"
                }),
                None,
                crate::codec::SeqOrTicket::Sequence(1),
                200,
            )
            .is_err()
        );
        let mut bad_cursor = BTreeMap::from([(genesis.address().to_string(), cur_seq + 3)]);
        let bad_inner_batch = crate::codec::queue_batch_all_or_nothing(
            &post_client4,
            &genesis,
            vec![
                json!({
                    "TransactionType": "Payment",
                    "Account": genesis.address(),
                    "Destination": s0_addr,
                    "Amount": "1000000"
                }),
                json!({
                    "TransactionType": "Payment",
                    "Account": genesis.address(),
                    "Destination": s0_addr,
                    "Amount": "1000000"
                }),
            ],
            &[],
            crate::codec::SeqOrTicket::Sequence(cur_seq),
            &mut bad_cursor,
            10,
            200,
        )?;
        let _ = post_client4.ledger_accept()?;
        assert!(crate::codec::verify_queued_batch(&post_client4, &bad_inner_batch).is_err());

        let mut empty_cursor = BTreeMap::new();
        assert!(
            crate::codec::queue_batch_all_or_nothing(
                &post_client4,
                &genesis,
                vec![
                    json!({
                        "TransactionType": "Payment",
                        "Account": genesis.address(),
                        "Destination": s0_addr,
                        "Amount": "1000000",
                        "TicketSequence": 999999
                    }),
                    json!({
                        "TransactionType": "Payment",
                        "Account": genesis.address(),
                        "Destination": s0_addr,
                        "Amount": "1000000",
                        "TicketSequence": 999998
                    }),
                ],
                &[],
                crate::codec::SeqOrTicket::Ticket(999_997),
                &mut empty_cursor,
                10,
                200,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn scripted_sweep_turn_with_anchor_persists_archivist_and_materializes()
    -> Result<(), Box<dyn std::error::Error>> {
        use league_core::{
            XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME, XRPL_RIPPLE_EPOCH_UNIX, XrplLedgerHeaderRef,
        };

        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(519);
        let (spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 7, schedule)?;
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node)?;
        let mut steward = GameTableSteward::bootstrap(&client, spec, 7, deal)?;

        steward.advance_to_commit()?;
        let mut reveals = Vec::new();
        for s in 0..4_u8 {
            let rev = OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([s + 11; 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(1), Seat(s), &rev)?;
            steward.submit_seat_commit_via_xrpld(s, ch, [s + 21; 32])?;
            reveals.push((s, rev));
        }
        steward.advance_to_reveal()?;
        for (s, rev) in reveals {
            steward.submit_seat_reveal_via_xrpld(s, rev)?;
        }

        let hash_for = |seq: u64| hex::encode_upper(Sha256::digest(seq.to_be_bytes()));
        let base_unix = DRAND_QUICKNET_GENESIS_UNIX + 6;
        let anchor = DrandLedgerAnchorProof {
            commit_close_unix: base_unix,
            headers: vec![
                XrplLedgerHeaderRef {
                    ledger_index: 700,
                    ledger_hash: hash_for(700),
                    parent_hash: hash_for(699),
                    close_time_ripple: base_unix - XRPL_RIPPLE_EPOCH_UNIX,
                    close_time_resolution: 10,
                    close_flags: 0,
                },
                XrplLedgerHeaderRef {
                    ledger_index: 701,
                    ledger_hash: hash_for(701),
                    parent_hash: hash_for(700),
                    close_time_ripple: (base_unix + 1) - XRPL_RIPPLE_EPOCH_UNIX,
                    close_time_resolution: 10,
                    close_flags: XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME,
                },
                XrplLedgerHeaderRef {
                    ledger_index: 702,
                    ledger_hash: hash_for(702),
                    parent_hash: hash_for(701),
                    close_time_ripple: (base_unix + 6) - XRPL_RIPPLE_EPOCH_UNIX,
                    close_time_resolution: 10,
                    close_flags: 0,
                },
            ],
        };
        let target_round = anchor.target_drand_round()?;
        assert_eq!(target_round, 9);

        // Pre-commit round is refused cleanly before sweep.
        let sig_early = quicknet_sig_for_round(2);
        assert!(matches!(
            steward.sweep_turn_with_anchor(&anchor, 2, &sig_early),
            Err(StewardError::BeaconNotPostCommit { .. })
        ));

        let sig_9 = quicknet_sig_for_round(target_round);
        let summary = steward.sweep_turn_with_anchor(&anchor, target_round, &sig_9)?;
        assert_eq!(summary.turn, 1);

        // Archivist mirror JSON round-trip preserves `drand_anchor` and materializes bit-identically.
        let mirror_bytes = steward.archivist().to_json_bytes()?;
        let reloaded = crate::ArchivistMirror::from_json_slice(&mirror_bytes)?;
        let mat = reloaded.materialize()?;
        assert_eq!(mat.logged_turns.len(), 1);
        assert_eq!(mat.logged_turns[0].drand_round, Some(9));
        assert_eq!(mat.logged_turns[0].commit_deadline_unix, Some(base_unix));
        assert_eq!(mat.logged_turns[0].drand_anchor.as_ref(), Some(&anchor));
        assert_eq!(mat.live_state_digests, steward.live_state_digests());
        Ok(())
    }

    #[test]
    fn testnet_ledger_client_full_stack_bootstrap_waves_turns_coordinator_and_three_wave_phoenix()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::phoenix::rehydrate_three_wave_phoenix;
        use crate::table_server::{StewardTableConfig, StewardTableCoordinator};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use league_ledger::{TESTNET_FAUCET, TESTNET_NETWORK_ID};
        use league_seat_types::TurnPacePreset;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet =
            Testnet::with_transport(node.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET)?;
        let fast_submit = SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_attempts: 3,
            ..SubmitPolicy::default()
        };
        let fast_funding = TestnetFundingConfig {
            close_time_poll_interval: Duration::ZERO,
            close_time_max_polls: 10,
            ..TestnetFundingConfig::default()
        };
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            fast_submit,
            fast_funding,
        );

        let schedule = DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7401);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 17, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 100 * UNIT_SCALE;
        }

        // Guard: mismatched explicit keyring length or regent presence must fail closed!
        let bad_kr = StewardKeyRing {
            steward_account: StandAloneAccount::generate_ed25519()?,
            seat_accounts: vec![StandAloneAccount::generate_ed25519()?],
            regent_accounts: vec![None],
        };
        assert!(
            GameTableSteward::bootstrap_with_keyring(
                &client,
                spec.clone(),
                17,
                deal.clone(),
                bad_kr
            )
            .is_err()
        );
        let bad_regent_kr = StewardKeyRing {
            steward_account: StandAloneAccount::generate_ed25519()?,
            seat_accounts: (0..4)
                .map(|_| StandAloneAccount::generate_ed25519())
                .collect::<Result<Vec<_>, _>>()?,
            regent_accounts: vec![None, None, None, None],
        };
        assert!(
            GameTableSteward::bootstrap_with_keyring(
                &client,
                spec.clone(),
                17,
                deal.clone(),
                bad_regent_kr
            )
            .is_err()
        );

        // Explicit keyring bootstrap on StandAlone also works (covers standalone keyring branch).
        {
            let sa_node = ScriptedXrplNode::new();
            let sa_client = StandAlone::with_transport("http://127.0.0.1:5005", sa_node)?;
            let mut sa_spec = spec.clone();
            sa_spec.seats[3].regent = None;
            let sa_kr = StewardKeyRing {
                steward_account: StandAloneAccount::generate_ed25519()?,
                seat_accounts: (0..4)
                    .map(|_| StandAloneAccount::generate_ed25519())
                    .collect::<Result<Vec<_>, _>>()?,
                regent_accounts: vec![
                    Some(StandAloneAccount::generate_ed25519()?),
                    Some(StandAloneAccount::generate_ed25519()?),
                    Some(StandAloneAccount::generate_ed25519()?),
                    None,
                ],
            };
            let sa_st = GameTableSteward::bootstrap_with_keyring(
                &sa_client,
                sa_spec,
                17,
                deal.clone(),
                sa_kr,
            )?;
            sa_st.assert_account_lines_parity()?;
        }

        // Full Testnet wave bootstrap with explicit keyring (covers bootstrap_table_accounts_testnet_waves).
        let explicit_kr = StewardKeyRing {
            steward_account: StandAloneAccount::generate_ed25519()?,
            seat_accounts: (0..4)
                .map(|_| StandAloneAccount::generate_ed25519())
                .collect::<Result<Vec<_>, _>>()?,
            regent_accounts: (0..4)
                .map(|_| Ok(Some(StandAloneAccount::generate_ed25519()?)))
                .collect::<Result<Vec<_>, StandAloneError>>()?,
        };
        let mut steward = GameTableSteward::bootstrap_with_keyring(
            &client,
            spec.clone(),
            17,
            deal.clone(),
            explicit_kr,
        )?;
        steward.assert_account_lines_parity()?;

        // Turn 1..=6 with wave commits/reveals, checks, escrows, charters, council, cartels, Regent Delegate!
        for t in 1..=6_u8 {
            if t == 1 {
                steward.submit_market_action(MarketAction::TownImport {
                    seat: 0,
                    good: AssetId::Raw(0),
                    amount: 2 * UNIT_SCALE,
                })?;
                steward.submit_market_action(MarketAction::TownImport {
                    seat: 0,
                    good: AssetId::Raw(1),
                    amount: 2 * UNIT_SCALE,
                })?;
                steward.submit_market_action(MarketAction::CreateCheck {
                    seat: 0,
                    check: CheckProposal {
                        payee: 2,
                        asset: AssetId::Cred,
                        send_max: 2 * UNIT_SCALE,
                        deliver_min: 2 * UNIT_SCALE,
                        due_turn: 1,
                        expiration_turn: 3,
                    },
                })?;
                let cond1 = compute_preimage_condition(&PreimageSecret([0x5Au8; 32]))?;
                steward.submit_market_action(MarketAction::CreateEscrow {
                    seat: 0,
                    escrow: EscrowProposal {
                        destination: 1,
                        asset: AssetId::Cred,
                        amount: 3 * UNIT_SCALE,
                        finish_after_turn: Some(1),
                        cancel_after_turn: 4,
                        condition_hash: Some(cond1),
                        bond: None,
                    },
                })?;
            }
            if t == 2 {
                steward.submit_market_action(MarketAction::StandForOffice {
                    seat: 0,
                    platform: CouncilPlatform {
                        proposed_tariffs_bps: vec![(0, (400, 0))],
                        cartel_admissions: vec![(1, 0), (1, 1)],
                        cartel_revocations: Vec::new(),
                    },
                })?;
                steward.submit_market_action(MarketAction::StandForOffice {
                    seat: 1,
                    platform: CouncilPlatform {
                        proposed_tariffs_bps: Vec::new(),
                        cartel_admissions: vec![(1, 0), (1, 1), (1, 2)],
                        cartel_revocations: Vec::new(),
                    },
                })?;
            }
            if t == 6 {
                // Leave 2 open checks + 1 open native escrow spanning the wipe!
                steward.submit_market_action(MarketAction::CreateCheck {
                    seat: 0,
                    check: CheckProposal {
                        payee: 2,
                        asset: AssetId::Cred,
                        send_max: 2 * UNIT_SCALE,
                        deliver_min: 2 * UNIT_SCALE,
                        due_turn: 7,
                        expiration_turn: 10,
                    },
                })?;
                steward.submit_market_action(MarketAction::CreateCheck {
                    seat: 1,
                    check: CheckProposal {
                        payee: 3,
                        asset: AssetId::Cred,
                        send_max: 2 * UNIT_SCALE,
                        deliver_min: 2 * UNIT_SCALE,
                        due_turn: 7,
                        expiration_turn: 10,
                    },
                })?;
                let cond6 = compute_preimage_condition(&PreimageSecret([0x7Cu8; 32]))?;
                steward.submit_market_action(MarketAction::CreateEscrow {
                    seat: 0,
                    escrow: EscrowProposal {
                        destination: 1,
                        asset: AssetId::Cred,
                        amount: 4 * UNIT_SCALE,
                        finish_after_turn: Some(7),
                        cancel_after_turn: 10,
                        condition_hash: Some(cond6),
                        bond: None,
                    },
                })?;
            }

            steward.advance_to_commit()?;
            let mut commit_specs = Vec::new();
            let mut reveals = Vec::new();
            for s in 0..4_u8 {
                let mut bundle = SealedOrderBundle::default();
                if t == 1 && s == 1 {
                    bundle.escrow_finishes.push(EscrowFinishUnlock {
                        escrow_id: 1,
                        preimage: Some(PreimageSecret([0x5Au8; 32])),
                    });
                }
                if t == 1 && s == 2 {
                    bundle.check_cashes.push(1);
                }
                if (t == 2 || t == 3) && s == 0 {
                    bundle.converter_runs.push(ConverterRunOrder {
                        recipe_idx: 0,
                        runs: 1,
                    });
                }
                if t == 4 {
                    bundle.council_vote = Some(CouncilVoteBallot {
                        trade_minister: 0,
                        cartel_chair: 1,
                    });
                }
                if t == 6 && s == 0 {
                    bundle.charter_bids.push(CharterBidOrder {
                        role: CharterRole::ClearinghouseBroker,
                        bid_cred: UNIT_SCALE,
                    });
                }
                let reveal = OrderReveal {
                    bundle,
                    salt: RevealSalt([s.wrapping_add(t).wrapping_mul(11).max(1); 32]),
                };
                let commitment = compute_order_commitment(table_id, Turn(t), Seat(s), &reveal)?;
                let preimage = [s.wrapping_add(t).wrapping_mul(13).max(1); 32];
                commit_specs.push((s, commitment, preimage));
                reveals.push((s, reveal));
            }
            if t == 3 {
                // Exercise invalid seat guards on wave commit/reveal and auto ticket replenishment!
                assert!(
                    steward
                        .submit_seat_commits_wave(&[
                            (99, league_core::CommitmentHash([0x11u8; 32]), [0x22u8; 32]),
                            (0, league_core::CommitmentHash([0x11u8; 32]), [0x22u8; 32])
                        ])
                        .is_err()
                );
                while steward.seat_tickets[0].remaining() >= TICKET_REPLENISH_THRESHOLD {
                    let _ = steward.seat_tickets[0].pop();
                }
            }
            let _ = steward.submit_seat_commits_wave(&commit_specs)?;
            steward.advance_to_reveal()?;
            if t == 3 {
                assert!(
                    steward
                        .submit_seat_reveals_wave(vec![
                            (
                                99,
                                OrderReveal {
                                    bundle: SealedOrderBundle::default(),
                                    salt: RevealSalt([1u8; 32]),
                                }
                            ),
                            (
                                0,
                                OrderReveal {
                                    bundle: SealedOrderBundle::default(),
                                    salt: RevealSalt([1u8; 32]),
                                }
                            ),
                        ])
                        .is_err()
                );
            }
            steward.submit_seat_reveals_wave(reveals)?;
            let round = steward.current_window().expected_drand_round;
            let sig = quicknet_sig_for_round(round);
            let _ = steward.sweep_turn(round, &sig)?;
            steward.assert_account_lines_parity()?;
        }

        // Open Turn 7 commit for Seat 0 so Phoenix also tests mid-turn commit escrow rehydration!
        steward.advance_to_commit()?;
        let t7_rev0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x71u8; 32]),
        };
        let t7_ch0 = compute_order_commitment(table_id, Turn(7), Seat(0), &t7_rev0)?;
        let _ = steward.submit_seat_commit_via_xrpld(0, t7_ch0, [0x72u8; 32])?;

        // Snapshot pre-wipe balances + digest, wipe Testnet, detect actNotFound, and run 3-Wave Phoenix!
        let mut pre_wipe_balances = Vec::new();
        for s in 0..4_u8 {
            pre_wipe_balances.push(steward.read_seat_balances_milli(s)?);
        }
        let pre_wipe_digests = steward.live_state_digests().to_vec();
        let disconnected = steward.into_disconnected();
        node.wipe_to_fresh_testnet(treasury.address());
        let mut reconnected = disconnected.reconnect(&client)?;
        let wipe_sig = reconnected.detect_wipe()?;
        assert!(matches!(
            wipe_sig,
            Some(WipeSignal::AuthorityAccountMissing { .. } | WipeSignal::LedgerRewind { .. })
        ));
        let phoenix_report = reconnected
            .rehydrate_if_wiped()?
            .ok_or("expected PhoenixRehydrationReport on Testnet wipe")?;
        assert_eq!(phoenix_report.turn, 7);
        assert!(phoenix_report.phoenix.total_batches_verified >= 4);
        assert_eq!(phoenix_report.phoenix.remapped_escrow_sequences.len(), 1);
        assert_eq!(phoenix_report.phoenix.remapped_check_ids.len(), 2);
        assert_eq!(phoenix_report.phoenix.remapped_commit_sequences.len(), 1);
        reconnected.assert_account_lines_parity()?;
        for s in 0..4_u8 {
            assert_eq!(
                reconnected.read_seat_balances_milli(s)?,
                pre_wipe_balances[usize::from(s)]
            );
        }
        assert_eq!(
            reconnected.live_state_digests(),
            pre_wipe_digests.as_slice()
        );

        // Settle Turn 7 post-rehydration: finish rehydrated escrow, cash both rehydrated checks,
        // and exercise Regent Delegate on Seat 3 (skipping Seat 3 commit)!
        let mut t7_specs = Vec::new();
        let mut t7_reveals = vec![(0_u8, t7_rev0)];
        for s in 1..=2_u8 {
            let mut bundle = SealedOrderBundle::default();
            if s == 1 {
                bundle.escrow_finishes.push(EscrowFinishUnlock {
                    escrow_id: 2,
                    preimage: Some(PreimageSecret([0x7Cu8; 32])),
                });
            }
            if s == 2 {
                bundle.check_cashes.push(2);
            }
            let rev = OrderReveal {
                bundle,
                salt: RevealSalt([s.wrapping_add(77); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(7), Seat(s), &rev)?;
            t7_specs.push((s, ch, [s.wrapping_add(88); 32]));
            t7_reveals.push((s, rev));
        }
        let _ = reconnected.submit_seat_commits_wave(&t7_specs)?;
        reconnected.advance_to_reveal()?;
        reconnected.submit_seat_reveals_wave(t7_reveals)?;
        let (_, reg_res) = reconnected.exercise_regent_delegation_on_xrpld(3)?;
        assert_eq!(reg_res, "tesSUCCESS");
        let r7 = reconnected.current_window().expected_drand_round;
        let sig7 = quicknet_sig_for_round(r7);
        let sum7 = reconnected.sweep_turn(r7, &sig7)?;
        assert_eq!(sum7.turn, 7);
        reconnected.assert_account_lines_parity()?;

        // Exercise public `rehydrate_three_wave_phoenix` entrypoint (mismatch guard + happy path)
        // plus StewardTableCoordinator over Testnet!
        let mat = reconnected.archivist().materialize()?;
        let mismatched_kr = StewardKeyRing {
            steward_account: StandAloneAccount::generate_ed25519()?,
            seat_accounts: (0..4)
                .map(|_| StandAloneAccount::generate_ed25519())
                .collect::<Result<Vec<_>, _>>()?,
            regent_accounts: (0..4)
                .map(|_| Ok(Some(StandAloneAccount::generate_ed25519()?)))
                .collect::<Result<Vec<_>, StandAloneError>>()?,
        };
        let mut rp = reconnected.reserve_pool().clone();
        assert!(
            rehydrate_three_wave_phoenix(
                &client,
                &WipeSignal::AuthorityAccountMissing {
                    authority_address: mismatched_kr.steward_account.address().to_owned(),
                },
                &mat,
                &mismatched_kr.steward_account,
                &mismatched_kr.seat_accounts,
                &mismatched_kr.regent_accounts,
                &mut rp,
            )
            .is_err()
        );
        let matching_kr = reconnected.keyring_clone()?;
        node.wipe_to_fresh_testnet(treasury.address());
        let pub_outcome = rehydrate_three_wave_phoenix(
            &client,
            &WipeSignal::AuthorityAccountMissing {
                authority_address: matching_kr.steward_account.address().to_owned(),
            },
            &mat,
            &matching_kr.steward_account,
            &matching_kr.seat_accounts,
            &matching_kr.regent_accounts,
            &mut rp,
        )?;
        assert!(pub_outcome.total_batches_verified >= 3);

        // Also test default fresh-keyring bootstrap + StewardTableCoordinator over TestnetLedgerClient!
        let st_coord = GameTableSteward::bootstrap(&client, spec.clone(), 17, deal)?;
        let mut coord = StewardTableCoordinator::new(
            st_coord,
            StewardTableConfig {
                network_id: TESTNET_NETWORK_ID,
                preset: TurnPacePreset::SeasonMode,
                clock_scale: 1,
                commodities: None,
            },
            |r| Ok(quicknet_sig_for_round(r)),
        )?;
        let _ = coord.check_clock_and_maybe_advance()?;
        // Second immediate poll hits the 2-second non-standalone remote header throttle cleanly!
        let _ = coord.check_clock_and_maybe_advance()?;

        // Exercise single-mint, single-check, OracleAuditor/CustomsInspector charters, and
        // None-regent branches of execute_three_wave_phoenix_testnet!
        let mut edge_mat = mat;
        let mut single_spec = spec;
        for (idx, s) in single_spec.seats.iter_mut().enumerate() {
            s.initial_cred = if idx == 0 { UNIT_SCALE } else { 0 };
        }
        edge_mat.engine = TurnEngine::new(single_spec)?;
        edge_mat.native_escrows.clear();
        edge_mat.active_commit_escrows.clear();
        edge_mat.native_checks.clear();
        edge_mat.native_checks.insert(
            99,
            crate::archivist::MirroredNativeCheck {
                check_id_engine: 99,
                drawer_seat: 0,
                payee_seat: 2,
                currency: asset_currency_code(AssetId::Cred)?,
                amount_milli: UNIT_SCALE,
                xrpl_check_id: "AA".repeat(32),
                due_turn: 8,
                expiration_turn: 12,
                create_tx_hash: None,
            },
        );
        edge_mat
            .active_charters
            .push(crate::archivist::MirroredCharter {
                role: CharterRole::OracleAuditor,
                holder: 1,
                expires_turn: 12,
                uri_hex: String::new(),
            });
        edge_mat
            .active_charters
            .push(crate::archivist::MirroredCharter {
                role: CharterRole::CustomsInspector,
                holder: 2,
                expires_turn: 12,
                uri_hex: String::new(),
            });
        let mut edge_regents = matching_kr.regent_accounts;
        edge_regents[3] = None;
        node.wipe_to_fresh_testnet(treasury.address());
        let edge_outcome = rehydrate_three_wave_phoenix(
            &client,
            &WipeSignal::AuthorityAccountMissing {
                authority_address: matching_kr.steward_account.address().to_owned(),
            },
            &edge_mat,
            &matching_kr.steward_account,
            &matching_kr.seat_accounts,
            &edge_regents,
            &mut rp,
        )?;
        assert_eq!(edge_outcome.remapped_check_ids.len(), 1);
        assert!(edge_outcome.remapped_escrow_sequences.is_empty());
        Ok(())
    }

    #[test]
    fn testnet_reveal_wave_partial_failure_and_consumed_escrow_retry_are_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::TESTNET_FAUCET;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet =
            Testnet::with_transport(node.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET)?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_attempts: 2,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7409);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 29, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 100 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 29, deal)?;

        // Part A: Partial EscrowFinish(commit) wave failure — seats 0, 1, 3 complete while seat 2 fails.
        steward.advance_to_commit()?;
        let mut t1_commits = Vec::new();
        let mut t1_reveals = Vec::new();
        for s in 0..4_u8 {
            let reveal = OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([s.wrapping_add(11); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(1), Seat(s), &reveal)?;
            t1_commits.push((s, ch, [s.wrapping_add(21); 32]));
            t1_reveals.push((s, reveal));
        }
        let _ = steward.submit_seat_commits_wave(&t1_commits)?;
        steward.advance_to_reveal()?;

        node.set_strict_escrow_finish_target(true);
        // Seats 0 and 1 succeed cleanly; seat 2 fails transiently on submit; seat 3 succeeds.
        node.set_fail_after_submits(2, 1);
        let partial_err = steward.submit_seat_reveals_wave(t1_reveals.clone());
        assert!(partial_err.is_err());
        assert!(steward.has_seat_reveal(0));
        assert!(steward.has_seat_reveal(1));
        assert!(steward.has_seat_reveal(3));
        assert!(!steward.has_seat_reveal(2));
        assert!(!steward.active_commit_escrows.contains_key(&0));
        assert!(steward.active_commit_escrows.contains_key(&2));

        // Retrying full `t1_reveals` must skip already-revealed seats without hitting `tecNO_TARGET`!
        let hashes = steward.submit_seat_reveals_wave_with_hashes(t1_reveals)?;
        assert_eq!(hashes.len(), 1);
        assert!(steward.has_seat_reveal(2));
        let r1 = steward.current_window().expected_drand_round;
        let _ = steward.sweep_turn(r1, &quicknet_sig_for_round(r1))?;

        // Part B: Crash between XRPL EscrowFinish validation and Archivist persistence -> retry hits `tecNO_TARGET`.
        steward.advance_to_commit()?;
        let mut t2_commits = Vec::new();
        let mut t2_reveals = Vec::new();
        for s in 0..4_u8 {
            let reveal = OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([s.wrapping_add(41); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(2), Seat(s), &reveal)?;
            t2_commits.push((s, ch, [s.wrapping_add(51); 32]));
            t2_reveals.push((s, reveal));
        }
        let _ = steward.submit_seat_commits_wave(&t2_commits)?;
        steward.advance_to_reveal()?;
        let arch_before_finish = steward.archivist().to_json_bytes()?;
        let kr = steward.keyring_clone()?;
        let reserve = steward.reserve_pool().clone();
        let prev_ledger = steward.last_observed_ledger;

        // Seat 0 consumes its EscrowCreate on-ledger while persisted `archivist` is still un-revealed.
        let seat0_escrow = steward
            .active_commit_escrows
            .get(&0)
            .cloned()
            .ok_or("missing seat 0 commit escrow")?;
        let ticket0 = steward.seat_tickets[0].pop();
        let (_, fin_res) = submit_escrow_finish_with_hash(
            &client,
            &kr.seat_accounts[0],
            json!({
                "Owner": kr.seat_accounts[0].address(),
                "OfferSequence": seat0_escrow.sequence,
                "Condition": seat0_escrow.condition_hex,
                "Fulfillment": seat0_escrow.fulfillment_hex
            }),
            PREIMAGE_32_FINISH_FEE_DROPS,
            ticket0,
        )?;
        assert_eq!(fin_res, "tesSUCCESS");

        let mut recovered = GameTableSteward::from_archivist_bytes(
            &client,
            &arch_before_finish,
            kr,
            reserve,
            prev_ledger,
        )?;
        assert!(!recovered.has_seat_reveal(0));
        assert!(
            recovered
                .active_commit_escrows
                .get(&0)
                .and_then(|rec| rec.create_tx_hash.as_ref())
                .is_some()
        );
        // Retry sees `tecNO_TARGET` on seat 0, verifies consumed escrow on-ledger, and finishes Turn 2!
        recovered.submit_seat_reveals_wave(t2_reveals)?;
        let r2 = recovered.current_window().expected_drand_round;
        let _ = recovered.sweep_turn(r2, &quicknet_sig_for_round(r2))?;
        recovered.assert_account_lines_parity()?;

        // Part C: Fabricated non-existent commit escrow MUST STILL fail closed on `tecNO_TARGET`!
        recovered.advance_to_commit()?;
        recovered.advance_to_reveal()?;
        recovered.active_commit_escrows.insert(
            0,
            CommitEscrowRecord {
                sequence: 999_999,
                condition_hex: seat0_escrow.condition_hex,
                fulfillment_hex: seat0_escrow.fulfillment_hex,
                create_tx_hash: None,
            },
        );
        let fabricated = recovered.submit_seat_reveal_via_xrpld(
            0,
            OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([0x99u8; 32]),
            },
        );
        assert!(matches!(
            fabricated,
            Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
                if result == "tecNO_TARGET"
        ));
        Ok(())
    }

    #[test]
    fn sync_credentials_ignores_only_tecnoentry_and_propagates_other_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = league_core::DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7415);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 31, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 1_000 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 31, deal)?;

        let run_charter_turn =
            |st: &mut GameTableSteward<'_, TestnetLedgerClient<ScriptedXrplNode>>,
             turn: u8,
             bidder: Option<u8>|
             -> Result<TurnSettlementSummary, StewardError> {
                st.advance_to_commit()?;
                let mut commits = Vec::new();
                let mut reveals = Vec::new();
                for s in 0..4_u8 {
                    let mut bundle = SealedOrderBundle::default();
                    if bidder == Some(s) {
                        bundle.charter_bids.push(CharterBidOrder {
                            role: CharterRole::ClearinghouseBroker,
                            bid_cred: UNIT_SCALE,
                        });
                    }
                    let reveal = OrderReveal {
                        bundle,
                        salt: RevealSalt([s.wrapping_add(turn).wrapping_mul(7).max(1); 32]),
                    };
                    let ch = compute_order_commitment(table_id, Turn(turn), Seat(s), &reveal)?;
                    commits.push((s, ch, [s.wrapping_add(turn).wrapping_add(3).max(1); 32]));
                    reveals.push((s, reveal));
                }
                let _ = st.submit_seat_commits_wave(&commits)?;
                st.advance_to_reveal()?;
                st.submit_seat_reveals_wave(reveals)?;
                let round = st.current_window().expected_drand_round;
                st.sweep_turn(round, &quicknet_sig_for_round(round))
            };

        // Play Turns 1..=6; Turn 6 (`turn % 6 == 0`) awards ClearinghouseBroker to seat 0.
        for t in 1..=5_u8 {
            let _ = run_charter_turn(&mut steward, t, None)?;
        }
        let s6 = run_charter_turn(&mut steward, 6, Some(0))?;
        assert!(
            s6.public_receipt
                .charters_awarded
                .contains(&(CharterRole::ClearinghouseBroker, 0))
        );

        // Delete seat 0's credential ahead of Turn 12 handoff and enforce strict `tecNO_ENTRY`
        // when missing on `CredentialDelete`: handoff to seat 1 MUST still succeed.
        node.set_strict_credential_delete_missing(true);
        let seat0_addr = steward
            .seat_account(0)
            .ok_or("missing seat 0")?
            .address()
            .to_owned();
        delete_credential(
            &client,
            steward.steward_account(),
            &seat0_addr,
            "CHARTER_BROKER",
        )?;
        for t in 7..=11_u8 {
            let _ = run_charter_turn(&mut steward, t, None)?;
        }
        let s12 = run_charter_turn(&mut steward, 12, Some(1))?;
        assert!(
            s12.public_receipt
                .charters_awarded
                .contains(&(CharterRole::ClearinghouseBroker, 1))
        );

        // Advance to Turn 18 (`turn % 6 == 0`) and stage seat 2's charter bid.
        for t in 13..=17_u8 {
            let _ = run_charter_turn(&mut steward, t, None)?;
        }
        steward.advance_to_commit()?;
        let mut commits_18 = Vec::new();
        let mut reveals_18 = Vec::new();
        for s in 0..4_u8 {
            let mut bundle = SealedOrderBundle::default();
            if s == 2 {
                bundle.charter_bids.push(CharterBidOrder {
                    role: CharterRole::ClearinghouseBroker,
                    bid_cred: UNIT_SCALE,
                });
            }
            let reveal = OrderReveal {
                bundle,
                salt: RevealSalt([s.wrapping_add(18).wrapping_mul(7).max(1); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(18), Seat(s), &reveal)?;
            commits_18.push((s, ch, [s.wrapping_add(18).wrapping_add(3).max(1); 32]));
            reveals_18.push((s, reveal));
        }
        let _ = steward.submit_seat_commits_wave(&commits_18)?;
        steward.advance_to_reveal()?;
        steward.submit_seat_reveals_wave(reveals_18)?;

        // Handoff to seat 2 while `CredentialDelete` fails with `tecINTERNAL` MUST propagate `TxFailed`
        // (and `sweep_turn` rolls back engine state so Turn 18 remains retryable!).
        node.set_fail_credential_delete_result(Some("tecINTERNAL".to_owned()));
        let round_18 = steward.current_window().expected_drand_round;
        let tx_err = steward.sweep_turn(round_18, &quicknet_sig_for_round(round_18));
        assert!(matches!(
            tx_err,
            Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
                if result == "tecINTERNAL"
        ));

        // Transport failure on `CredentialDelete` MUST also propagate (never silently ignored).
        node.set_fail_credential_delete_result(None);
        node.set_fail_credential_delete_transport(true);
        let transport_err = steward.sweep_turn(round_18, &quicknet_sig_for_round(round_18));
        assert!(transport_err.is_err());
        assert!(!matches!(
            transport_err,
            Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
                if result == "tecNO_ENTRY"
        ));
        Ok(())
    }

    #[test]
    fn charter_credential_expiration_tracks_season_mode_turn_span_and_phoenix()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 43_200,
        };
        let exp_from_period =
            charter_credential_expiration_ripple(815_000_000, 6, 400, Some(schedule))?;
        assert_eq!(exp_from_period, 815_000_000 + 6 * 43_200 + 3_600);

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let short_schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7419);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 33, short_schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 1_000 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap_with_ripple_turn_span_and_keyring(
            &client, spec, 33, deal, 43_200, None,
        )?;
        for turn in 1..=6_u8 {
            steward.advance_to_commit()?;
            let mut commits = Vec::new();
            let mut reveals = Vec::new();
            for s in 0..4_u8 {
                let mut bundle = SealedOrderBundle::default();
                if turn == 6 && s == 0 {
                    bundle.charter_bids.push(CharterBidOrder {
                        role: CharterRole::ClearinghouseBroker,
                        bid_cred: UNIT_SCALE,
                    });
                }
                let reveal = OrderReveal {
                    bundle,
                    salt: RevealSalt([s.wrapping_add(turn).wrapping_mul(5).max(1); 32]),
                };
                let ch = compute_order_commitment(table_id, Turn(turn), Seat(s), &reveal)?;
                commits.push((s, ch, [s.wrapping_add(turn).wrapping_add(7).max(1); 32]));
                reveals.push((s, reveal));
            }
            let _ = steward.submit_seat_commits_wave(&commits)?;
            steward.advance_to_reveal()?;
            steward.submit_seat_reveals_wave(reveals)?;
            let round = steward.current_window().expected_drand_round;
            let _ = steward.sweep_turn(round, &quicknet_sig_for_round(round))?;
        }

        let steward_addr = steward.steward_account().address().to_owned();
        let seat0_addr = steward
            .seat_account(0)
            .ok_or("missing seat 0")?
            .address()
            .to_owned();
        let live_exp = node
            .credential_expiration(&steward_addr, &seat0_addr, "CHARTER_BROKER")
            .ok_or("missing live CHARTER_BROKER expiration")?;
        assert!(
            u64::from(live_exp) >= 815_000_000 + 6 * 43_200 + 3_600,
            "expected SeasonMode 6-turn charter expiration >= 262_800s ahead, got {live_exp}"
        );

        node.wipe_to_fresh_testnet(treasury.address());
        let rehydrated = steward.rehydrate_if_wiped()?;
        assert!(rehydrated.is_some());
        let phoenix_exp = node
            .credential_expiration(&steward_addr, &seat0_addr, "CHARTER_BROKER")
            .ok_or("missing post-Phoenix CHARTER_BROKER expiration")?;
        assert!(
            u64::from(phoenix_exp) >= 815_000_000 + 6 * 43_200 + 3_600,
            "expected post-Phoenix SeasonMode 6-turn charter expiration, got {phoenix_exp}"
        );
        Ok(())
    }

    #[test]
    fn charter_retention_and_replacement_across_turn_6k_reconnect_and_phoenix()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7422);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 43, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 500 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 43, deal)?;
        let steward_addr = steward.steward_account().address().to_owned();
        let seat0_addr = steward
            .seat_account(0)
            .ok_or("missing seat 0")?
            .address()
            .to_owned();
        let seat1_addr = steward
            .seat_account(1)
            .ok_or("missing seat 1")?
            .address()
            .to_owned();

        // Play Turns 1..=11: Seat 0 wins ClearinghouseBroker at Turn 6 (expires_turn == 12).
        for turn in 1..=11_u8 {
            steward.advance_to_commit()?;
            let mut commits = Vec::new();
            let mut reveals = Vec::new();
            for s in 0..4_u8 {
                let mut bundle = SealedOrderBundle::default();
                if turn == 6 && s == 0 {
                    bundle.charter_bids.push(CharterBidOrder {
                        role: CharterRole::ClearinghouseBroker,
                        bid_cred: UNIT_SCALE,
                    });
                }
                let reveal = OrderReveal {
                    bundle,
                    salt: RevealSalt([s.wrapping_add(turn).wrapping_mul(7).max(1); 32]),
                };
                let ch = compute_order_commitment(table_id, Turn(turn), Seat(s), &reveal)?;
                commits.push((s, ch, [s.wrapping_add(turn).wrapping_add(9).max(1); 32]));
                reveals.push((s, reveal));
            }
            let _ = steward.submit_seat_commits_wave(&commits)?;
            steward.advance_to_reveal()?;
            steward.submit_seat_reveals_wave(reveals)?;
            let round = steward.current_window().expected_drand_round;
            let _ = steward.sweep_turn(round, &quicknet_sig_for_round(round))?;
        }

        // At Turn 12 (6k), ArchivistMirror replay must still retain Turn 6's charter (expires_turn == 12).
        assert_eq!(steward.turn(), 12);
        let mat_turn12 = steward.archivist().materialize()?;
        assert!(mat_turn12.active_charters.iter().any(|ch| {
            ch.role == CharterRole::ClearinghouseBroker && ch.holder == 0 && ch.expires_turn == 12
        }));

        // Reconnect + Phoenix at Turn 12 must retain last_charter_holders[ClearinghouseBroker] == 0
        // and re-issue CHARTER_BROKER to Seat 0 on the fresh ledger.
        let disconnected = steward.into_disconnected();
        node.wipe_to_fresh_testnet(treasury.address());
        let mut reconnected = disconnected.reconnect(&client)?;
        assert_eq!(
            reconnected
                .last_charter_holders
                .get(&CharterRole::ClearinghouseBroker),
            Some(&0)
        );
        let phoenix = reconnected
            .rehydrate_if_wiped()?
            .ok_or("expected Phoenix rehydration at turn 12")?;
        assert_eq!(phoenix.turn, 12);
        assert_eq!(
            reconnected
                .last_charter_holders
                .get(&CharterRole::ClearinghouseBroker),
            Some(&0)
        );
        assert!(node.has_credential(&steward_addr, &seat0_addr, "CHARTER_BROKER"));

        // On Turn 12 sweep, Seat 1 wins ClearinghouseBroker; Seat 0's credential must be deleted
        // and Seat 1 must hold the newly issued CHARTER_BROKER credential.
        reconnected.advance_to_commit()?;
        let mut t12_commits = Vec::new();
        let mut t12_reveals = Vec::new();
        for s in 0..4_u8 {
            let mut bundle = SealedOrderBundle::default();
            if s == 1 {
                bundle.charter_bids.push(CharterBidOrder {
                    role: CharterRole::ClearinghouseBroker,
                    bid_cred: 2 * UNIT_SCALE,
                });
            }
            let reveal = OrderReveal {
                bundle,
                salt: RevealSalt([s.wrapping_add(12).wrapping_mul(7).max(1); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(12), Seat(s), &reveal)?;
            t12_commits.push((s, ch, [s.wrapping_add(12).wrapping_add(9).max(1); 32]));
            t12_reveals.push((s, reveal));
        }
        let _ = reconnected.submit_seat_commits_wave(&t12_commits)?;
        reconnected.advance_to_reveal()?;
        reconnected.submit_seat_reveals_wave(t12_reveals)?;
        let round12 = reconnected.current_window().expected_drand_round;
        let _ = reconnected.sweep_turn(round12, &quicknet_sig_for_round(round12))?;

        assert_eq!(reconnected.turn(), 13);
        assert!(!node.has_credential(&steward_addr, &seat0_addr, "CHARTER_BROKER"));
        assert!(node.has_credential(&steward_addr, &seat1_addr, "CHARTER_BROKER"));
        let mat_turn13 = reconnected.archivist().materialize()?;
        assert!(mat_turn13.active_charters.iter().any(|ch| {
            ch.role == CharterRole::ClearinghouseBroker && ch.holder == 1 && ch.expires_turn == 18
        }));
        Ok(())
    }

    #[test]
    fn native_escrow_and_check_deadlines_track_season_mode_turn_span_and_phoenix()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::{SubmitPolicy, XrplRpcClient};
        use league_ledger::client::Testnet;
        use std::time::Duration;

        // 1. Direct helper checks across short (60s), LiveClub (900s), and SeasonMode (43_200s).
        let short_sched = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (short_fa, short_ca) =
            native_escrow_deadlines_ripple(815_000_000, 1, Some(2), 4, 60, Some(short_sched))?;
        assert_eq!(short_fa, Some(815_000_000 + 60));
        assert_eq!(short_ca, 815_000_000 + 3 * 60);
        let short_chk = native_check_expiration_ripple(815_000_000, 1, 4, 60, Some(short_sched))?;
        assert_eq!(short_chk, 815_000_000 + 3 * 120);

        let live_club_sched = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 900,
            turn_period_secs: 900,
        };
        let (lc_fa, lc_ca) =
            native_escrow_deadlines_ripple(815_000_000, 1, Some(2), 4, 400, Some(live_club_sched))?;
        assert_eq!(lc_fa, Some(815_000_000 + 900));
        assert_eq!(lc_ca, 815_000_000 + 3 * 900 + 120);
        assert!(lc_ca > lc_fa.unwrap_or(0));

        let season_sched = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 43_200,
        };
        let (sm_fa, sm_ca) =
            native_escrow_deadlines_ripple(815_000_000, 1, Some(2), 4, 400, Some(season_sched))?;
        assert_eq!(sm_fa, Some(815_000_000 + 43_200));
        assert_eq!(sm_ca, 815_000_000 + 3 * 43_200 + 120);
        assert!(sm_ca > sm_fa.unwrap_or(0));
        let sm_chk = native_check_expiration_ripple(815_000_000, 1, 4, 400, Some(season_sched))?;
        assert_eq!(sm_chk, 815_000_000 + 3 * 43_200 + 120);

        // 2. End-to-end SeasonMode (43_200s) live CreateEscrow/CreateCheck + Testnet Phoenix.
        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let table_id = TableId(7423);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 47, season_sched)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 500 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap_with_ripple_turn_span_and_keyring(
            &client,
            spec.clone(),
            47,
            deal.clone(),
            43_320,
            None,
        )?;

        let (_, live_base_close) = client.validated_close_time()?;
        steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: 5 * UNIT_SCALE,
                deliver_min: 5 * UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        let escrow_cond = compute_preimage_condition(&PreimageSecret([0x44_u8; 32]))?;
        steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 2,
                asset: AssetId::Cred,
                amount: 5 * UNIT_SCALE,
                finish_after_turn: Some(2),
                cancel_after_turn: 4,
                condition_hash: Some(escrow_cond),
                bond: None,
            },
        })?;

        let live_esc = steward
            .native_escrows
            .get(&1)
            .ok_or("missing live native escrow")?;
        let live_fa = live_esc
            .finish_after_ripple
            .ok_or("missing live finish_after_ripple")?;
        assert!(live_fa >= live_base_close + 43_320);
        assert!(live_esc.cancel_after_ripple >= live_base_close + 3 * 43_320 + 120);
        assert!(live_esc.cancel_after_ripple > live_fa);
        let live_esc_hash = live_esc
            .create_tx_hash
            .as_deref()
            .ok_or("missing live escrow tx hash")?;
        let live_esc_tx = client.lookup_tx(live_esc_hash)?;
        let live_esc_json = live_esc_tx
            .get("tx_json")
            .or_else(|| live_esc_tx.get("tx"))
            .ok_or("missing live escrow tx_json")?;
        assert_eq!(
            live_esc_json.get("FinishAfter").and_then(Value::as_u64),
            Some(live_fa)
        );
        assert_eq!(
            live_esc_json.get("CancelAfter").and_then(Value::as_u64),
            Some(live_esc.cancel_after_ripple)
        );

        let live_chk_hash = steward
            .native_checks
            .get(&1)
            .and_then(|c| c.create_tx_hash.as_deref())
            .ok_or("missing live check tx hash")?;
        let live_chk_tx = client.lookup_tx(live_chk_hash)?;
        let live_chk_json = live_chk_tx
            .get("tx_json")
            .or_else(|| live_chk_tx.get("tx"))
            .ok_or("missing live check tx_json")?;
        let live_chk_exp = live_chk_json
            .get("Expiration")
            .and_then(Value::as_u64)
            .ok_or("missing live check Expiration")?;
        assert!(live_chk_exp >= live_base_close + 3 * 43_320 + 120);

        steward.advance_to_commit()?;
        let rev0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x31_u8; 32]),
        };
        let ch0 = compute_order_commitment(table_id, Turn(1), Seat(0), &rev0)?;
        let commit0 = steward.submit_seat_commit_via_xrpld(0, ch0, [0x32_u8; 32])?;
        let commit_tx = client.lookup_tx(&commit0.tx_hash)?;
        let commit_json = commit_tx
            .get("tx_json")
            .or_else(|| commit_tx.get("tx"))
            .ok_or("missing commit tx_json")?;
        let commit_cancel_after = commit_json
            .get("CancelAfter")
            .and_then(Value::as_u64)
            .ok_or("missing commit CancelAfter")?;
        assert!(commit_cancel_after >= live_base_close + 43_320);

        // Wipe and rehydrate via Testnet Phoenix: re-created escrow & check must retain 43_320s spans.
        let disconnected = steward.into_disconnected();
        node.wipe_to_fresh_testnet(treasury.address());
        let mut reconnected = disconnected.reconnect(&client)?;
        let _ = reconnected
            .rehydrate_if_wiped()?
            .ok_or("expected Testnet Phoenix rehydration")?;

        let phx_esc = reconnected
            .native_escrows
            .get(&1)
            .ok_or("missing post-Phoenix native escrow")?;
        let phx_fa = phx_esc
            .finish_after_ripple
            .ok_or("missing post-Phoenix finish_after_ripple")?;
        assert!(phx_fa >= 815_000_000 + 43_320);
        assert!(phx_esc.cancel_after_ripple >= 815_000_000 + 3 * 43_320 + 120);
        assert!(phx_esc.cancel_after_ripple > phx_fa);

        let phx_esc_hash = phx_esc
            .create_tx_hash
            .as_deref()
            .ok_or("missing post-Phoenix escrow hash")?;
        let phx_esc_tx = client.lookup_tx(phx_esc_hash)?;
        let phx_esc_json = phx_esc_tx
            .get("tx_json")
            .or_else(|| phx_esc_tx.get("tx"))
            .ok_or("missing post-Phoenix escrow tx_json")?;
        let phx_ledger_fa = phx_esc_json
            .get("FinishAfter")
            .and_then(Value::as_u64)
            .ok_or("missing post-Phoenix FinishAfter")?;
        let phx_ledger_ca = phx_esc_json
            .get("CancelAfter")
            .and_then(Value::as_u64)
            .ok_or("missing post-Phoenix CancelAfter")?;
        assert!(phx_ledger_fa >= 815_000_000 + 43_320);
        assert!(phx_ledger_ca >= 815_000_000 + 3 * 43_320 + 120);
        assert!(phx_ledger_ca > phx_ledger_fa);

        let phx_chk_hash = reconnected
            .native_checks
            .get(&1)
            .and_then(|c| c.create_tx_hash.as_deref())
            .ok_or("missing post-Phoenix check hash")?;
        let phx_chk_tx = client.lookup_tx(phx_chk_hash)?;
        let phx_chk_json = phx_chk_tx
            .get("tx_json")
            .or_else(|| phx_chk_tx.get("tx"))
            .ok_or("missing post-Phoenix check tx_json")?;
        let phx_chk_exp = phx_chk_json
            .get("Expiration")
            .and_then(Value::as_u64)
            .ok_or("missing post-Phoenix Check Expiration")?;
        assert!(phx_chk_exp >= 815_000_000 + 3 * 43_320 + 120);

        // 3. Also verify standalone Phoenix (turn_period_secs = 43_200 with turn_span_ripple_secs = 400).
        let sa_node = ScriptedXrplNode::new();
        let sa_client = StandAlone::with_transport("http://127.0.0.1:5005", sa_node.clone())?;
        let mut sa_steward = GameTableSteward::bootstrap(&sa_client, spec, 47, deal)?;
        sa_steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: 2 * UNIT_SCALE,
                deliver_min: 2 * UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 4,
            },
        })?;
        sa_steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 2,
                asset: AssetId::Cred,
                amount: 2 * UNIT_SCALE,
                finish_after_turn: Some(2),
                cancel_after_turn: 4,
                condition_hash: Some(escrow_cond),
                bond: None,
            },
        })?;
        let sa_disc = sa_steward.into_disconnected();
        sa_node.wipe_to_fresh_genesis();
        let sa_post_client = StandAlone::with_transport("http://127.0.0.1:5005", sa_node)?;
        let mut sa_post = sa_disc.reconnect(&sa_post_client)?;
        let _ = sa_post
            .rehydrate_if_wiped()?
            .ok_or("expected standalone Phoenix rehydration")?;
        let sa_phx_esc = sa_post
            .native_escrows
            .get(&1)
            .ok_or("missing standalone post-Phoenix escrow")?;
        assert!(
            sa_phx_esc.finish_after_ripple.unwrap_or(0) >= 815_000_000 + 43_200,
            "expected standalone Phoenix FinishAfter >= 43_200s ahead"
        );
        assert!(
            sa_phx_esc.cancel_after_ripple >= 815_000_000 + 3 * 43_200 + 120,
            "expected standalone Phoenix CancelAfter >= 3 * 43_200 + 120s ahead"
        );
        let sa_chk_hash = sa_post
            .native_checks
            .get(&1)
            .and_then(|c| c.create_tx_hash.as_deref())
            .ok_or("missing standalone post-Phoenix check hash")?;
        let sa_chk_tx = sa_post_client.lookup_tx(sa_chk_hash)?;
        let sa_chk_json = sa_chk_tx
            .get("tx_json")
            .or_else(|| sa_chk_tx.get("tx"))
            .ok_or("missing standalone post-Phoenix check tx_json")?;
        let sa_chk_exp = sa_chk_json
            .get("Expiration")
            .and_then(Value::as_u64)
            .ok_or("missing standalone post-Phoenix check Expiration")?;
        assert!(sa_chk_exp >= 815_000_000 + 3 * 43_200 + 120);
        Ok(())
    }

    #[test]
    fn cartel_chair_admissions_and_revocations_sync_on_ledger_credentials()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury.clone_ed25519()?,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7420);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 37, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 500 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 37, deal)?;
        let steward_addr = steward.steward_account().address().to_owned();
        let seat_addrs: Vec<String> = (0..4_u8)
            .map(|s| {
                steward
                    .seat_account(s)
                    .ok_or("missing seat account")
                    .map(|acc| acc.address().to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?;

        for turn in 1..=8_u8 {
            if turn == 4 {
                steward.submit_market_action(MarketAction::StandForOffice {
                    seat: 0,
                    platform: CouncilPlatform {
                        proposed_tariffs_bps: Vec::new(),
                        cartel_admissions: vec![(1, 0), (1, 1)],
                        cartel_revocations: Vec::new(),
                    },
                })?;
            } else if turn == 8 {
                steward.submit_market_action(MarketAction::StandForOffice {
                    seat: 0,
                    platform: CouncilPlatform {
                        proposed_tariffs_bps: Vec::new(),
                        cartel_admissions: vec![(1, 2)],
                        cartel_revocations: vec![(1, 1)],
                    },
                })?;
            }

            steward.advance_to_commit()?;
            let mut commits = Vec::new();
            let mut reveals = Vec::new();
            for s in 0..4_u8 {
                let mut bundle = SealedOrderBundle::default();
                if turn == 4 || turn == 8 {
                    bundle.council_vote = Some(CouncilVoteBallot {
                        trade_minister: 3,
                        cartel_chair: 0,
                    });
                }
                let reveal = OrderReveal {
                    bundle,
                    salt: RevealSalt([s.wrapping_add(turn).wrapping_mul(11).max(1); 32]),
                };
                let ch = compute_order_commitment(table_id, Turn(turn), Seat(s), &reveal)?;
                commits.push((s, ch, [s.wrapping_add(turn).wrapping_add(13).max(1); 32]));
                reveals.push((s, reveal));
            }
            let _ = steward.submit_seat_commits_wave(&commits)?;
            steward.advance_to_reveal()?;
            steward.submit_seat_reveals_wave(reveals)?;
            let round = steward.current_window().expected_drand_round;
            let summary = steward.sweep_turn(round, &quicknet_sig_for_round(round))?;
            if turn == 4 {
                assert!(node.has_credential(&steward_addr, &seat_addrs[0], "CARTEL_1"));
                assert!(node.has_credential(&steward_addr, &seat_addrs[1], "CARTEL_1"));
                assert!(!node.has_credential(&steward_addr, &seat_addrs[2], "CARTEL_1"));
            } else if turn == 8 {
                assert!(summary.public_receipt.cartel_evictions.is_empty());
                assert!(node.has_credential(&steward_addr, &seat_addrs[0], "CARTEL_1"));
                assert!(!node.has_credential(&steward_addr, &seat_addrs[1], "CARTEL_1"));
                assert!(node.has_credential(&steward_addr, &seat_addrs[2], "CARTEL_1"));
            }
        }

        // Disconnect + reconnect preserves `cartel_member_credentials` via `TurnSwept` replay,
        // and Phoenix re-creates active Domain 1 credentials for `{0, 2}` only.
        let disconnected = steward.into_disconnected();
        let mut reconnected = disconnected.reconnect(&client)?;
        assert_eq!(
            reconnected.cartel_member_credentials.get(&1),
            Some(&BTreeSet::from([0_u8, 2_u8]))
        );
        node.wipe_to_fresh_testnet(treasury.address());
        let _ = reconnected.rehydrate_if_wiped()?;
        assert!(node.has_credential(&steward_addr, &seat_addrs[0], "CARTEL_1"));
        assert!(!node.has_credential(&steward_addr, &seat_addrs[1], "CARTEL_1"));
        assert!(node.has_credential(&steward_addr, &seat_addrs[2], "CARTEL_1"));
        Ok(())
    }

    #[test]
    fn submit_market_action_and_sweep_turn_roll_back_on_xrpl_failures_and_retry_idempotently()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7421);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 41, schedule)?;
        for seat in &mut spec.seats {
            seat.initial_cred = 100 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 41, deal)?;

        // Turn 1: Create Check #1 (cashable on Turn 2), Check #2 (bounces on Turn 2), and Vault Escrow #1.
        steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: 5 * UNIT_SCALE,
                deliver_min: 5 * UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 6,
            },
        })?;
        let snapshot_digest = steward.engine.state_digest()?;
        let snapshot_actions = steward.turn_market_actions.len();

        // Inject transient RPC failure on CheckCancel and PostOffer: engine & steward mirrors MUST roll back.
        node.set_fail_after_submits(0, 1);
        let cancel_err = steward.submit_market_action(MarketAction::CancelCheck {
            seat: 0,
            check_id: 1,
        });
        assert!(cancel_err.is_err());
        assert_eq!(steward.engine.state_digest()?, snapshot_digest);
        assert_eq!(steward.turn_market_actions.len(), snapshot_actions);
        assert!(steward.native_checks.contains_key(&1));

        node.set_fail_after_submits(0, 1);
        let offer_err = steward.submit_market_action(MarketAction::PostOffer {
            seat: 1,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(0),
                amount: UNIT_SCALE,
                price_per_unit_cred: 2 * UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        });
        assert!(offer_err.is_err());
        assert_eq!(steward.engine.state_digest()?, snapshot_digest);
        assert_eq!(steward.turn_market_actions.len(), snapshot_actions);

        steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 1,
                asset: AssetId::Cred,
                send_max: 200 * UNIT_SCALE,
                deliver_min: 200 * UNIT_SCALE,
                due_turn: 2,
                expiration_turn: 6,
            },
        })?;
        let escrow_secret = [0x5Au8; 32];
        let escrow_cond = compute_preimage_condition(&PreimageSecret(escrow_secret))?;
        steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 2,
            escrow: EscrowProposal {
                destination: 3,
                asset: AssetId::Cred,
                amount: 5 * UNIT_SCALE,
                finish_after_turn: None,
                cancel_after_turn: 6,
                condition_hash: Some(escrow_cond),
                bond: None,
            },
        })?;
        assert!(
            steward
                .native_escrows
                .get(&1)
                .and_then(|e| e.create_tx_hash.as_ref())
                .is_some()
        );
        assert!(
            steward
                .native_checks
                .get(&1)
                .and_then(|c| c.create_tx_hash.as_ref())
                .is_some()
        );

        // Complete Turn 1 normally.
        steward.advance_to_commit()?;
        let mut c1 = Vec::new();
        let mut r1 = Vec::new();
        for s in 0..4_u8 {
            let rev = OrderReveal {
                bundle: SealedOrderBundle::default(),
                salt: RevealSalt([s.wrapping_add(1).wrapping_mul(17); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(1), Seat(s), &rev)?;
            c1.push((s, ch, [s.wrapping_add(19); 32]));
            r1.push((s, rev));
        }
        let _ = steward.submit_seat_commits_wave(&c1)?;
        steward.advance_to_reveal()?;
        steward.submit_seat_reveals_wave(r1)?;
        let round1 = steward.current_window().expected_drand_round;
        let _ = steward.sweep_turn(round1, &quicknet_sig_for_round(round1))?;

        // Turn 2: Unlock Escrow #1 + present Checks #1 (cashed) and #2 (bounced -> seat 0 tier Aaa -> Bbb).
        steward.advance_to_commit()?;
        let mut c2 = Vec::new();
        let mut r2 = Vec::new();
        for s in 0..4_u8 {
            let mut bundle = SealedOrderBundle::default();
            if s == 1 {
                bundle.check_cashes = vec![1, 2];
            } else if s == 3 {
                bundle.escrow_finishes = vec![EscrowFinishUnlock {
                    escrow_id: 1,
                    preimage: Some(PreimageSecret(escrow_secret)),
                }];
            }
            let rev = OrderReveal {
                bundle,
                salt: RevealSalt([s.wrapping_add(2).wrapping_mul(23); 32]),
            };
            let ch = compute_order_commitment(table_id, Turn(2), Seat(s), &rev)?;
            c2.push((s, ch, [s.wrapping_add(29); 32]));
            r2.push((s, rev));
        }
        let _ = steward.submit_seat_commits_wave(&c2)?;
        steward.advance_to_reveal()?;
        steward.submit_seat_reveals_wave(r2)?;

        // Fail mid-sweep at `CredentialDelete` AFTER EscrowFinish(#1) and CheckCash(#1) executed on-ledger.
        node.set_strict_escrow_finish_target(true);
        node.set_strict_check_cash_target(true);
        node.set_fail_credential_delete_result(Some("tecINTERNAL".to_owned()));
        let round2 = steward.current_window().expected_drand_round;
        let sweep_err = steward.sweep_turn(round2, &quicknet_sig_for_round(round2));
        assert!(
            matches!(
                sweep_err,
                Err(StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. }))
                    if result == "tecINTERNAL"
            ),
            "unexpected sweep_err: {sweep_err:?}"
        );

        // Full mirror state MUST be rolled back cleanly to pre-sweep Turn 2 Reveal.
        assert_eq!(steward.turn(), 2);
        assert_eq!(steward.phase(), TurnPhase::Reveal);
        assert!(steward.native_escrows.contains_key(&1));
        assert!(steward.native_checks.contains_key(&1));
        assert_eq!(steward.last_credit_tiers[0], CreditTier::Aaa);
        assert_eq!(steward.logged_turns.len(), 1);
        assert_eq!(steward.live_state_digests.len(), 1);

        // Clear fault and retry: already-consumed Escrow(#1) & Check(#1) recover idempotently via
        // validated create_tx_hash + account_objects absence, reaching 0-divergence parity!
        node.set_fail_credential_delete_result(None);
        let summary2 = steward.sweep_turn(round2, &quicknet_sig_for_round(round2))?;
        assert_eq!(summary2.turn, 2);
        assert!(summary2.public_receipt.escrows_finished.contains(&1));
        assert!(summary2.public_receipt.checks_cashed.contains(&1));
        assert!(summary2.public_receipt.checks_bounced.contains(&2));
        assert!(steward.native_escrows.is_empty());
        assert!(steward.native_checks.is_empty());
        assert_eq!(steward.last_credit_tiers[0], CreditTier::Bbb);
        steward.assert_account_lines_parity()?;
        Ok(())
    }

    #[test]
    fn steward_ticket_pool_refreshes_or_invalidates_across_action_and_reconcile()
    -> Result<(), Box<dyn std::error::Error>> {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 60,
            turn_period_secs: 60,
        };
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(4105), 4, 31, schedule)?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())?;
        let mut steward = GameTableSteward::bootstrap(&client, spec, 31, deal)?;
        let initial_steward_tickets = steward.steward_tickets.remaining();
        assert!(initial_steward_tickets > 0);
        assert!(!steward.steward_tickets.is_dirty());

        // 1. mirror_seat_free_delta_after_action (Clawback): refresh when account_objects is up,
        //    invalidate when account_objects fails, then recover on retry.
        let post_offer = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(0),
                amount: UNIT_SCALE,
                price_per_unit_cred: 5 * UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        };
        node.set_fail_after_submits(0, 1);
        assert!(steward.submit_market_action(post_offer.clone()).is_err());
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), initial_steward_tickets);

        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.submit_market_action(post_offer.clone()).is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        steward.submit_market_action(post_offer)?;
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(
            steward.steward_tickets.remaining(),
            initial_steward_tickets - 1
        );

        // 2. mirror_seat_free_delta_after_action (Payment via CancelOffer): invalidate then recover.
        let cancel_offer = MarketAction::CancelOffer {
            seat: 0,
            offer_id: 1,
        };
        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.submit_market_action(cancel_offer.clone()).is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        steward.submit_market_action(cancel_offer)?;
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(
            steward.steward_tickets.remaining(),
            initial_steward_tickets - 2
        );

        // 3. reconcile_balances_via_batch single-leg Clawback & Payment paths.
        let s0_addr = steward
            .seat_account(0)
            .ok_or("missing seat 0")?
            .address()
            .to_string();
        let st_addr = steward.steward_account().address().to_string();
        let cred_code = asset_currency_code(AssetId::Cred)?;

        if let Some(bal) = node.state.borrow_mut().lines.get_mut(&(
            s0_addr.clone(),
            st_addr.clone(),
            cred_code.clone(),
        )) {
            *bal += 100;
        }
        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.reconcile_balances_via_batch().is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        let _ = steward.reconcile_balances_via_batch()?;
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(
            steward.steward_tickets.remaining(),
            initial_steward_tickets - 3
        );

        if let Some(bal) = node
            .state
            .borrow_mut()
            .lines
            .get_mut(&(s0_addr, st_addr, cred_code))
        {
            *bal -= 100;
        }
        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.reconcile_balances_via_batch().is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        let _ = steward.reconcile_balances_via_batch()?;
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(
            steward.steward_tickets.remaining(),
            initial_steward_tickets - 4
        );
        Ok(())
    }

    #[test]
    fn steward_batch_failure_refreshes_or_invalidates_steward_tickets()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(7422), 4, 43, schedule)?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 43, deal)?;
        let initial_steward_tickets = steward.steward_tickets.remaining();
        assert!(initial_steward_tickets >= 10);
        assert!(!steward.steward_tickets.is_dirty());

        // 1. TownImport multi-leg submit_steward_batch failure refreshes on healthy RPC,
        //    invalidates when account_objects fails, and recovers cleanly on retry.
        let import_action = MarketAction::TownImport {
            seat: 0,
            good: AssetId::Raw(0),
            amount: UNIT_SCALE,
        };
        node.set_fail_after_submits(0, 1);
        assert!(steward.submit_market_action(import_action.clone()).is_err());
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), initial_steward_tickets);

        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.submit_market_action(import_action.clone()).is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        steward.submit_market_action(import_action)?;
        assert!(!steward.steward_tickets.is_dirty());
        let after_import_tickets = steward.steward_tickets.remaining();
        assert_eq!(after_import_tickets, initial_steward_tickets - 3);

        // 2. Multi-leg reconcile_balances_via_batch -> submit_steward_batch failure.
        let s0_addr = steward
            .seat_account(0)
            .ok_or("missing seat 0")?
            .address()
            .to_owned();
        let s1_addr = steward
            .seat_account(1)
            .ok_or("missing seat 1")?
            .address()
            .to_owned();
        let st_addr = steward.steward_account().address().to_owned();
        let cred_code = asset_currency_code(AssetId::Cred)?;
        {
            let mut st = node.state.borrow_mut();
            if let Some(bal) = st
                .lines
                .get_mut(&(s0_addr, st_addr.clone(), cred_code.clone()))
            {
                *bal += 100;
            }
            if let Some(bal) = st.lines.get_mut(&(s1_addr, st_addr, cred_code)) {
                *bal += 100;
            }
        }
        node.set_fail_after_submits(0, 1);
        assert!(steward.reconcile_balances_via_batch().is_err());
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), after_import_tickets);

        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.reconcile_balances_via_batch().is_err());
        assert!(steward.steward_tickets.is_dirty());
        assert_eq!(steward.steward_tickets.remaining(), 0);

        node.set_fail_account_objects(false);
        let (hashes, inners) = steward.reconcile_balances_via_batch()?;
        assert_eq!(hashes.len(), 1);
        assert_eq!(inners, 2);
        assert!(!steward.steward_tickets.is_dirty());
        assert_eq!(
            steward.steward_tickets.remaining(),
            after_import_tickets - 3
        );
        steward.assert_account_lines_parity()?;
        Ok(())
    }

    #[test]
    fn commit_and_reveal_waves_preserve_seat_tickets_on_duplicate_or_invalid_input()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ledger_client::{TestnetFundingConfig, TestnetLedgerClient};
        use crate::testnet_submit::SubmitPolicy;
        use league_ledger::client::Testnet;
        use std::time::Duration;

        let treasury = StandAloneAccount::generate_ed25519()?;
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let testnet = Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet")?;
        let client = TestnetLedgerClient::with_config(
            &testnet,
            treasury,
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 3,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 10,
                ..TestnetFundingConfig::default()
            },
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let table_id = TableId(7423);
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 47, schedule)?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }
        let mut steward = GameTableSteward::bootstrap(&client, spec, 47, deal)?;
        steward.advance_to_commit()?;

        let rev0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x11_u8; 32]),
        };
        let rev1 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x22_u8; 32]),
        };
        let rev1_alt = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x33_u8; 32]),
        };
        let ch0 = compute_order_commitment(table_id, Turn(1), Seat(0), &rev0)?;
        let ch1 = compute_order_commitment(table_id, Turn(1), Seat(1), &rev1)?;
        let ch1_alt = compute_order_commitment(table_id, Turn(1), Seat(1), &rev1_alt)?;
        let p0 = [0xA1_u8; 32];
        let p1 = [0xA2_u8; 32];

        let s0_before = steward.seat_tickets[0].remaining();
        let s1_before = steward.seat_tickets[1].remaining();
        assert!(s0_before >= TICKET_REPLENISH_THRESHOLD);
        assert!(s1_before >= TICKET_REPLENISH_THRESHOLD);

        // 1a. Invalid later seat index fails upfront without popping seat 0's ticket.
        assert!(
            steward
                .submit_seat_commits_wave(&[(0, ch0, p0), (99, ch1, p1)])
                .is_err()
        );
        assert_eq!(steward.seat_tickets[0].remaining(), s0_before);
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(!steward.has_seat_commitment(0));

        // 1b. Conflicting duplicate commit for seat 1 fails upfront without popping seat 0.
        assert!(
            steward
                .submit_seat_commits_wave(&[(0, ch0, p0), (1, ch1, p1), (1, ch1_alt, p1)])
                .is_err()
        );
        assert_eq!(steward.seat_tickets[0].remaining(), s0_before);
        assert_eq!(steward.seat_tickets[1].remaining(), s1_before);
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(!steward.seat_tickets[1].is_dirty());

        // 1c. Mid-wave RPC + account_objects outage invalidates popped pools, then recovers cleanly.
        node.set_fail_after_submits(0, 2);
        node.set_fail_account_objects(true);
        assert!(
            steward
                .submit_seat_commits_wave(&[(0, ch0, p0), (1, ch1, p1)])
                .is_err()
        );
        assert!(steward.seat_tickets[0].is_dirty());
        assert!(steward.seat_tickets[1].is_dirty());
        assert_eq!(steward.seat_tickets[0].remaining(), 0);
        assert_eq!(steward.seat_tickets[1].remaining(), 0);

        // 1d. Identical duplicate entry deduplicates cleanly after recovery (1 ticket per seat).
        node.set_fail_account_objects(false);
        let verified_commits =
            steward.submit_seat_commits_wave(&[(0, ch0, p0), (0, ch0, p0), (1, ch1, p1)])?;
        assert_eq!(verified_commits.len(), 2);
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(!steward.seat_tickets[1].is_dirty());
        assert_eq!(steward.seat_tickets[0].remaining(), s0_before - 1);
        assert_eq!(steward.seat_tickets[1].remaining(), s1_before - 1);

        // Advance to Reveal: seats 0 & 1 hold active commit escrows; seat 2 does not.
        steward.advance_to_reveal()?;
        let s0_rev_before = steward.seat_tickets[0].remaining();
        let s1_rev_before = steward.seat_tickets[1].remaining();

        // 2a. Conflicting duplicate reveal fails upfront without popping seat 0's ticket.
        assert!(
            steward
                .submit_seat_reveals_wave(vec![(0, rev0.clone()), (0, rev1_alt.clone())])
                .is_err()
        );
        assert_eq!(steward.seat_tickets[0].remaining(), s0_rev_before);
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(!steward.has_seat_reveal(0));

        // 2b. Mixed escrow (seat 0) + failing non-escrow reveal (seat 2) processes non-escrow
        //     validation before popping seat 0's ticket.
        assert!(
            steward
                .submit_seat_reveals_wave(vec![(0, rev0.clone()), (2, rev1_alt)])
                .is_err()
        );
        assert_eq!(steward.seat_tickets[0].remaining(), s0_rev_before);
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(!steward.has_seat_reveal(0));

        // 2c. Identical duplicate reveal deduplicates and consumes 1 ticket per escrow seat.
        let reveal_hashes = steward.submit_seat_reveals_wave_with_hashes(vec![
            (0, rev0.clone()),
            (0, rev0),
            (1, rev1),
        ])?;
        assert_eq!(reveal_hashes.len(), 2);
        assert_eq!(steward.seat_tickets[0].remaining(), s0_rev_before - 1);
        assert_eq!(steward.seat_tickets[1].remaining(), s1_rev_before - 1);
        Ok(())
    }
}

fn build_ledger_proof_view(
    validated_ledger_index: u64,
    network_id: u32,
    authority_address: &str,
    table_domain_id: &str,
    verified_batches: usize,
    verified_inner_legs: usize,
    last_settled_turn: u8,
) -> league_seat_types::LedgerProofView {
    league_seat_types::LedgerProofView {
        validated_ledger_index: u32::try_from(validated_ledger_index).unwrap_or(u32::MAX),
        network_id,
        authority_address: authority_address.to_owned(),
        table_domain_id: table_domain_id.to_owned(),
        verified_batches: u32::try_from(verified_batches).unwrap_or(u32::MAX),
        verified_inner_legs: u32::try_from(verified_inner_legs).unwrap_or(u32::MAX),
        last_settled_turn,
    }
}

#[cfg(test)]
mod steward_proof_tests {
    use super::build_ledger_proof_view;

    #[test]
    fn ledger_proof_view_maps_counters_and_saturates_u32_cleanly() {
        let proof = build_ledger_proof_view(
            312,
            21337,
            "rStewardAuthorityPublic11111111111",
            "deadbeef",
            6,
            24,
            4,
        );
        assert_eq!(proof.validated_ledger_index, 312);
        assert_eq!(proof.network_id, 21337);
        assert_eq!(
            proof.authority_address,
            "rStewardAuthorityPublic11111111111"
        );
        assert_eq!(proof.table_domain_id, "deadbeef");
        assert_eq!(proof.verified_batches, 6);
        assert_eq!(proof.verified_inner_legs, 24);
        assert_eq!(proof.last_settled_turn, 4);

        let sat = build_ledger_proof_view(u64::MAX, 1, "rA", "d", 0, 0, 0);
        assert_eq!(sat.validated_ledger_index, u32::MAX);
    }

    #[test]
    fn single_non_zero_initial_cred_mints_to_actual_target_seat() {
        let schedule = league_core::DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 60,
            turn_period_secs: 60,
        };
        let (mut spec, deal) = league_core::TableSpec::standard_game_chiral_ring_with_mandates(
            league_core::TableId(4102),
            4,
            19,
            schedule,
        )
        .unwrap_or_else(|e| panic!("spec: {e}"));
        for (idx, s) in spec.seats.iter_mut().enumerate() {
            s.initial_cred = if idx == 2 { 5_000 } else { 0 };
        }
        let node = super::tests::ScriptedXrplNode::new();
        let client =
            league_standalone::client::StandAlone::with_transport("http://127.0.0.1:5005", node)
                .unwrap_or_else(|e| panic!("client: {e}"));
        let steward = super::GameTableSteward::bootstrap_with_ripple_turn_span_and_keyring(
            &client, spec, 19, deal, 180, None,
        )
        .unwrap_or_else(|e| panic!("bootstrap single non-seat0 mint: {e}"));
        steward
            .assert_account_lines_parity()
            .unwrap_or_else(|e| panic!("parity: {e}"));
        let cred_code = crate::amount::asset_currency_code(league_core::AssetId::Cred)
            .unwrap_or_else(|e| panic!("cred code: {e}"));
        let bal0 = steward
            .read_seat_balances_milli(0)
            .unwrap_or_else(|e| panic!("bal0: {e}"));
        let bal2 = steward
            .read_seat_balances_milli(2)
            .unwrap_or_else(|e| panic!("bal2: {e}"));
        assert_eq!(bal0.get(&cred_code).copied().unwrap_or(0), 0);
        assert_eq!(bal2.get(&cred_code).copied().unwrap_or(0), 5_000);
        assert_eq!(steward.turn_span_ripple_secs(), 180);
    }

    #[test]
    fn seat_ticket_pool_invalidates_after_submit_and_refresh_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::GameTableSteward;
        use league_core::{
            AssetId, DrandSchedule, EscrowProposal, MarketAction, PreimageSecret, UNIT_SCALE,
            compute_preimage_condition,
        };
        use league_standalone::client::StandAlone;

        let schedule = DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 60,
            turn_period_secs: 60,
        };
        let (mut spec, deal) = league_core::TableSpec::standard_game_chiral_ring_with_mandates(
            league_core::TableId(4103),
            4,
            29,
            schedule,
        )?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }
        let node = super::tests::ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())?;
        let mut steward = GameTableSteward::bootstrap(&client, spec, 29, deal)?;
        assert!(steward.seat_tickets[0].remaining() > 0);
        assert!(!steward.seat_tickets[0].is_dirty());

        let escrow_cond = compute_preimage_condition(&PreimageSecret([0x33_u8; 32]))?;
        let action = MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 1,
                asset: AssetId::Cred,
                amount: 5 * UNIT_SCALE,
                finish_after_turn: None,
                cancel_after_turn: 4,
                condition_hash: Some(escrow_cond),
                bond: None,
            },
        };

        // Fail the EscrowCreate submit AND the subsequent ticket refresh_from_ledger:
        // pool must be invalidated (empty + dirty) instead of keeping stale popped state.
        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(steward.submit_market_action(action.clone()).is_err());
        assert!(steward.seat_tickets[0].is_dirty());
        assert_eq!(steward.seat_tickets[0].remaining(), 0);

        // Once account_objects recovers, the next submit re-syncs cleanly from ledger and succeeds.
        node.set_fail_account_objects(false);
        steward.submit_market_action(action)?;
        assert!(!steward.seat_tickets[0].is_dirty());
        assert!(steward.seat_tickets[0].remaining() > 0);
        Ok(())
    }

    #[test]
    fn seat_commit_submit_failure_refreshes_or_invalidates_seat_ticket_pool()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::GameTableSteward;
        use league_core::{
            DrandSchedule, OrderReveal, RevealSalt, SealedOrderBundle, Seat, Turn, UNIT_SCALE,
            compute_order_commitment,
        };
        use league_standalone::client::StandAlone;

        let schedule = DrandSchedule {
            turn_1_close_unix: league_core::DRAND_QUICKNET_GENESIS_UNIX + 60,
            turn_period_secs: 60,
        };
        let (mut spec, deal) = league_core::TableSpec::standard_game_chiral_ring_with_mandates(
            league_core::TableId(4104),
            4,
            37,
            schedule,
        )?;
        for s in &mut spec.seats {
            s.initial_cred = 100 * UNIT_SCALE;
        }
        let node = super::tests::ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node.clone())?;
        let mut steward = GameTableSteward::bootstrap(&client, spec, 37, deal)?;
        steward.advance_to_commit()?;
        let initial_seat_tickets = steward.seat_tickets[0].remaining();
        assert!(initial_seat_tickets > 0);
        assert!(!steward.seat_tickets[0].is_dirty());

        let reveal = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([0x11_u8; 32]),
        };
        let comm = compute_order_commitment(league_core::TableId(4104), Turn(1), Seat(0), &reveal)?;

        // Fail EscrowCreate submit while account_objects is healthy -> pool refreshes to unspent count.
        node.set_fail_after_submits(0, 1);
        assert!(
            steward
                .submit_seat_commit_via_xrpld(0, comm, [0x22_u8; 32])
                .is_err()
        );
        assert!(!steward.seat_tickets[0].is_dirty());
        assert_eq!(steward.seat_tickets[0].remaining(), initial_seat_tickets);

        // Fail both EscrowCreate submit and account_objects -> pool invalidates instead of drifting.
        node.set_fail_after_submits(0, 1);
        node.set_fail_account_objects(true);
        assert!(
            steward
                .submit_seat_commit_via_xrpld(0, comm, [0x22_u8; 32])
                .is_err()
        );
        assert!(steward.seat_tickets[0].is_dirty());
        assert_eq!(steward.seat_tickets[0].remaining(), 0);

        // Once account_objects recovers, retry re-syncs from ledger and commits cleanly.
        node.set_fail_account_objects(false);
        let _ = steward.submit_seat_commit_via_xrpld(0, comm, [0x22_u8; 32])?;
        assert!(!steward.seat_tickets[0].is_dirty());
        assert_eq!(
            steward.seat_tickets[0].remaining(),
            initial_seat_tickets - 1
        );
        Ok(())
    }
}
