//! 5-step flat, idempotent startup crash reconciler over [`XrplRpcClient`] and [`StewardStore`]
//! (`Phase 4a Card 4a.4`, Seed #71 Track D).
//!
//! Executes strictly in order before emitting any new network mutation:
//! 1. **Verify network identity & detect ledger wipes:** Queries `server_info` (`network_id`) and
//!    `account_info(Steward, validated=true)`. If `validated_ledger.seq < last_validated_ledger_index`,
//!    `actNotFound`, or [`detect_ledger_wipe`] fires, aborts normal resumption and returns
//!    [`ReconcileOutcome::NeedsPhoenixRehydration`] with zero network mutations.
//! 2. **Audit `candidate_outer_hashes` for the first incomplete `step_idx`:** Queries
//!    [`XrplRpcClient::lookup_tx`] across all non-reverted candidate hashes (failing over from
//!    `s.altnet` to archival `clio.altnet` on public Testnet).
//! 3. **Reconcile validated outer hits (`validated == true`):**
//!    - Standalone steps (`Clawback`, `EscrowFinish`, `OracleSet`, `Delegate`): pins receipt +
//!      ledger header into `archivist_pinned_ledgers`, marks `ValidatedSuccess` (or
//!      `RejectedPermanent` on `tec*`), and advances to `step_idx + 1`.
//!    - `BatchV1_1` (`tfAllOrNothing`): verifies every pre-computed `inner_hash` (`validated == true`,
//!      `ParentBatchID == outer_hash`, `meta.TransactionResult == "tesSUCCESS"`). If outer validated
//!      `tesSUCCESS` while all inner hashes return `txnNotFound`, records `outer_hash` in
//!      `reverted_outer_hashes`, verifies live `account_lines(validated=true)` matches the pinned
//!      pre-step balance snapshot (failing closed on divergence!), and returns
//!      [`ReconcileAction::ReplaceOuterTicket`] preserving inner tickets `T_1..T_k`.
//! 4. **Handle in-flight vs expired unvalidated candidates:**
//!    - `L_val <= step.last_ledger_seq`: returns [`ReconcileAction::ResubmitExistingBlob`] (and
//!      optionally resubmits `step.signed_blob` idempotently without changing tickets or hashes).
//!    - `L_val > step.last_ledger_seq`: verifies continuous `complete_ledgers` coverage over
//!      `[step.submitted_at_ledger_a..=step.last_ledger_seq]` via [`complete_ledgers_covers`]. On
//!      history gap, marks `HistoryGapBlocked` and fails closed with [`StewardError::HistoryGap`].
//!      When continuously covered with all candidates `txnNotFound`, marks `ExpiredConfirmed`
//!      (`tefMAX_LEDGER`, zero tickets burned) and returns [`ReconcileAction::ResignSameTickets`]
//!      with `next_lls = L_val + 6`.
//! 5. **Enforce post-sweep `account_lines(validated=true)` parity gate:** Transitions
//!    `Turn(t) -> Completed` or opens `Turn(t + 1)` and invokes
//!    [`StewardStore::checkpoint_truncate`] **only after** every step in Turn `t` reaches
//!    `ValidatedSuccess` and live `account_lines(validated=true)` across Steward + all seats
//!    matches expected integer milli-unit balances with `0` divergence.

use std::collections::BTreeMap;

use league_core::{AssetId, TurnPhase, Units};
use league_ledger::client::{LedgerError, complete_ledgers_covers};
use league_season::{WipeProbeInput, WipeSignal, detect_ledger_wipe};
use league_seat_types::TurnPacePreset;
use league_standalone::client::StandAloneError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::amount::{asset_currency_code, parse_iou_milli_exact};
use crate::archivist::{ArchivistEvent, ArchivistMirror};
use crate::error::StewardError;
use crate::store::{
    PinnedLedgerRecordKind, PinnedLedgerRow, StewardStore, TableClockPhase, TableClockStateRow,
    TxIntentStatus, WalCheckpointStats, XrplTxIntentRow,
};
use crate::testnet_submit::{TESTNET_LAST_LEDGER_OFFSET, XrplRpcClient};

/// Expected validated IOU balances for one seat used in pre-step revert checks (Step 3) and
/// post-sweep parity verification (Step 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatBalanceExpectation {
    /// Classic XRPL `r...` address of the seat.
    pub xrpl_address: String,
    /// Expected integer milli-unit balances keyed by currency code (`CRED`, `R00`, `M00`, ...).
    pub balances_milli: BTreeMap<String, Units>,
}

/// Complete expected validated `account_lines` balance snapshot across Steward and all seats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLinesBalanceSnapshot {
    /// Classic XRPL `r...` address of the table Steward/Authority issuer account.
    pub steward_address: String,
    /// Expected per-seat balances keyed by `seat_id`.
    pub seat_balances: BTreeMap<u8, SeatBalanceExpectation>,
}

/// Parameters for one flat, idempotent startup reconciliation pass ([`reconcile_on_startup`]).
#[derive(Debug, Clone)]
pub struct ReconcileRequest {
    /// Classic XRPL `r...` address of the table Steward/Authority account.
    pub steward_address: String,
    /// Expected XRPL `network_id` (`1` for public Testnet, `21337` for stand-alone).
    pub expected_network_id: u32,
    /// Optional previously recorded genesis/ledger-1 hash for wipe detection.
    pub previous_genesis_hash: Option<String>,
    /// Turn pace preset used when opening `Turn(t + 1)` after Step 5 parity succeeds.
    pub preset: TurnPacePreset,
    /// Expected post-sweep `account_lines` balances verified at Step 5 once all steps succeed.
    pub expected_post_sweep_balances: Option<AccountLinesBalanceSnapshot>,
    /// When `true`, Step 4 immediately submits `step.signed_blob` idempotently while `L_val <= LLS`.
    pub auto_resubmit_in_flight: bool,
    /// When `true`, Step 5 transitions `table_clock_state` to `Completed` rather than `Turn(t + 1)`.
    pub season_closes_after_turn: bool,
}

/// Action required by the caller to finish an incomplete settlement step after startup audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileAction {
    /// No candidate hash validated yet and `L_val <= last_ledger_seq`; keep exact signed blob and
    /// tickets intact (optionally already resubmitted when `resubmitted == true`).
    ResubmitExistingBlob {
        /// Original hex-encoded signed transaction blob.
        signed_blob: String,
        /// Original `LastLedgerSequence` upper bound.
        last_ledger_seq: u32,
        /// Latest validated ledger sequence observed (`<= last_ledger_seq`).
        observed_validated_ledger: u64,
        /// `true` if `reconcile_on_startup` already sent an idempotent `submit` RPC call.
        resubmitted: bool,
        /// Preliminary `engine_result` returned by `submit`, if `resubmitted == true`.
        preliminary_result: Option<String>,
    },
    /// Outer `BatchV1_1` validated `tesSUCCESS` while `tfAllOrNothing` reverted all inner legs:
    /// pre-step `account_lines` parity passed, only `burned_outer_ticket` was consumed, and all
    /// `preserved_inner_tickets` / `preserved_inner_hashes` remain reusable verbatim with a fresh
    /// outer `TicketSequence`.
    ReplaceOuterTicket {
        /// Outer `Batch` hash recorded in `reverted_outer_hashes`.
        reverted_outer_hash: String,
        /// Consumed outer `TicketSequence`, if ticketed.
        burned_outer_ticket: Option<u32>,
        /// Unconsumed inner `TicketSequence` assignments preserved verbatim.
        preserved_inner_tickets: Vec<u32>,
        /// Pre-computed inner hashes preserved verbatim.
        preserved_inner_hashes: Vec<String>,
    },
    /// Every candidate outer hash is confirmed absent across continuously covered
    /// `[submitted_at_ledger_a..=last_ledger_seq]` (`tefMAX_LEDGER`, zero tickets burned); re-sign
    /// reusing the identical outer and inner tickets with `next_lls = L_val + 6` and refreshed fee.
    ResignSameTickets {
        /// Recommended next `LastLedgerSequence` (`L_val + 6`).
        next_lls: u32,
        /// Preserved outer `TicketSequence` (`None` if sequence-based).
        outer_ticket: Option<u32>,
        /// Preserved inner `TicketSequence` assignments.
        inner_tickets: Vec<u32>,
        /// Preserved pre-computed inner hashes.
        inner_hashes: Vec<String>,
        /// Validated ledger sequence `L_val` (`> previous last_ledger_seq`).
        observed_validated_ledger: u64,
    },
}

/// Terminal outcome of one [`reconcile_on_startup`] pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Step 1 detected a Testnet reset, ledger rewind, or missing Steward authority (`actNotFound`);
    /// zero mutations were emitted — run the 3-wave Phoenix State Rehydrator.
    NeedsPhoenixRehydration {
        /// Structured wipe signal from `league-season`.
        wipe_signal: WipeSignal,
    },
    /// Table was not mid-settlement (`xrpl_tx_intents` empty for active turn); safe to resume
    /// normal coordinator operation.
    IdleReady {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Persisted coordinator phase.
        phase: TableClockPhase,
        /// Validated ledger sequence verified at startup.
        observed_validated_ledger: u64,
    },
    /// First incomplete settlement step requires caller action (resubmit, replace outer ticket, or
    /// re-sign expired intent with identical tickets).
    NeedsAction {
        /// Active turn (`1..=32`).
        turn: u8,
        /// First incomplete `step_idx`.
        step_idx: u32,
        /// XRPL transaction type label.
        tx_kind: String,
        /// Exact idempotent action to execute next.
        action: ReconcileAction,
    },
    /// A step validated on-ledger with a non-`tesSUCCESS` terminal code (`tec*`), receipt pinned.
    StepRejectedPermanent {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Rejected `step_idx`.
        step_idx: u32,
        /// XRPL transaction type label.
        tx_kind: String,
        /// Validated outer transaction hash.
        outer_hash: String,
        /// Validated `meta.TransactionResult`.
        engine_result: String,
    },
    /// Step 5 passed: every step in `completed_turn` is `ValidatedSuccess`, live
    /// `account_lines(validated=true)` matched expected milli-units with `0` divergence,
    /// `table_clock_state` transitioned atomically, and `PRAGMA wal_checkpoint(TRUNCATE)` succeeded.
    TurnCompleted {
        /// Completed turn (`1..=32`).
        completed_turn: u8,
        /// Newly opened turn (`Some(completed_turn + 1)`), or `None` when the season closed.
        next_turn: Option<u8>,
        /// Validated ledger index anchoring turn completion / next turn open.
        settled_ledger_index: u64,
        /// `PRAGMA wal_checkpoint(TRUNCATE)` result.
        wal_checkpoint: WalCheckpointStats,
    },
}

/// Canonical `archivist_pinned_ledgers.record_key` for a pre-step `account_lines` snapshot.
#[must_use]
pub fn pre_step_snapshot_key(turn: u8, step_idx: u32) -> String {
    format!("turn:{turn}:step:{step_idx}")
}

/// Canonical `archivist_pinned_ledgers.record_key` for a post-sweep `account_lines` snapshot.
#[must_use]
pub fn post_sweep_snapshot_key(turn: u8) -> String {
    format!("turn:{turn}:post_sweep")
}

/// Canonical `archivist_pinned_ledgers.record_key` for a pinned validated ledger header.
#[must_use]
pub fn ledger_header_pin_key(ledger_index: u64) -> String {
    format!("ledger:{ledger_index}")
}

/// Executes the 5-step flat, idempotent startup crash reconciler over `client` and `store`.
pub fn reconcile_on_startup(
    client: &dyn XrplRpcClient,
    store: &StewardStore,
    req: &ReconcileRequest,
) -> Result<ReconcileOutcome, StewardError> {
    let clock = store.load_table_clock_state()?.ok_or_else(|| {
        StewardError::Storage(
            "cannot reconcile on startup: missing table_clock_state row".to_owned(),
        )
    })?;

    // Step 1: Verify network identity and detect ledger wipes before ANY network mutation.
    if client.network_id() != req.expected_network_id {
        return Err(StewardError::Protocol(format!(
            "startup reconcile network_id mismatch: client reports {}, expected {}",
            client.network_id(),
            req.expected_network_id
        )));
    }
    let server_head = query_server_identity_and_head(client, req.expected_network_id)?;
    let authority_exists = probe_authority_exists(client, &req.steward_address)?;
    let observed_genesis_hash = if req.previous_genesis_hash.is_some() {
        query_genesis_hash_if_available(client)
    } else {
        None
    };

    if let Some(wipe_signal) = detect_ledger_wipe(&WipeProbeInput {
        authority_address: &req.steward_address,
        authority_exists: Some(authority_exists),
        previous_ledger: Some(clock.last_validated_ledger_index),
        observed_ledger: Some(server_head.validated_seq),
        previous_genesis_hash: req.previous_genesis_hash.as_deref(),
        observed_genesis_hash: observed_genesis_hash.as_deref(),
    }) {
        return Ok(ReconcileOutcome::NeedsPhoenixRehydration { wipe_signal });
    }
    if clock.last_validated_ledger_index > 0
        && server_head.validated_seq < clock.last_validated_ledger_index
    {
        return Ok(ReconcileOutcome::NeedsPhoenixRehydration {
            wipe_signal: WipeSignal::LedgerRewind {
                previous_ledger: clock.last_validated_ledger_index,
                observed_ledger: server_head.validated_seq,
            },
        });
    }

    // Step 2: Audit `candidate_outer_hashes` for the first incomplete `step_idx`.
    let intents = store.list_tx_intents_for_turn(clock.turn)?;
    let pre_sweep_settling_resumable = clock.phase == TableClockPhase::Settling
        && req.expected_post_sweep_balances.is_none()
        && intents.iter().all(|intent| {
            intent.status == TxIntentStatus::ValidatedSuccess
                && matches!(
                    intent.tx_kind.as_str(),
                    "CommitWave" | "RevealWave" | "Delegate"
                )
        });
    if pre_sweep_settling_resumable
        || (intents.is_empty() && clock.phase != TableClockPhase::Settling)
        || (clock.phase == TableClockPhase::Completed
            && intents
                .iter()
                .all(|intent| intent.status == TxIntentStatus::ValidatedSuccess))
    {
        return Ok(ReconcileOutcome::IdleReady {
            turn: clock.turn,
            phase: clock.phase,
            observed_validated_ledger: server_head.validated_seq,
        });
    }

    for mut intent in intents {
        if intent.status == TxIntentStatus::ValidatedSuccess {
            continue;
        }
        if intent.status == TxIntentStatus::RejectedPermanent {
            return Ok(ReconcileOutcome::StepRejectedPermanent {
                turn: intent.turn,
                step_idx: intent.step_idx,
                tx_kind: intent.tx_kind,
                outer_hash: intent.precomputed_outer_hash,
                engine_result: "RejectedPermanent".to_owned(),
            });
        }

        let candidates = effective_candidate_hashes(&intent);
        if let Some(hit) =
            find_validated_candidate_full(client, &candidates, &intent.reverted_outer_hashes)?
        {
            match reconcile_validated_hit(client, store, &mut intent, hit)? {
                StepHitDisposition::ValidatedAdvance => continue,
                StepHitDisposition::Outcome(outcome) => return Ok(outcome),
            }
        }

        // Step 4: No candidate validated yet — distinguish in-flight (`L_val <= LLS`) vs expired.
        let latest_head = query_server_identity_and_head(client, req.expected_network_id)?;
        if latest_head.validated_seq <= u64::from(intent.last_ledger_seq) {
            let (resubmitted, preliminary_result) = if req.auto_resubmit_in_flight
                && !intent.signed_blob.is_empty()
            {
                let reply = client.rpc_call("submit", json!({ "tx_blob": intent.signed_blob }))?;
                let prelim = reply
                    .get("engine_result")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                intent.status = TxIntentStatus::Submitted;
                store.upsert_tx_intent(&intent)?;
                (true, Some(prelim))
            } else {
                (false, None)
            };
            return Ok(ReconcileOutcome::NeedsAction {
                turn: intent.turn,
                step_idx: intent.step_idx,
                tx_kind: intent.tx_kind,
                action: ReconcileAction::ResubmitExistingBlob {
                    signed_blob: intent.signed_blob,
                    last_ledger_seq: intent.last_ledger_seq,
                    observed_validated_ledger: latest_head.validated_seq,
                    resubmitted,
                    preliminary_result,
                },
            });
        }

        // Re-check all non-reverted candidates once AFTER observing `L_val > LLS` so a tx landing
        // at the exact `LastLedgerSequence` boundary is never misclassified as expired.
        if let Some(hit) =
            find_validated_candidate_full(client, &candidates, &intent.reverted_outer_hashes)?
        {
            match reconcile_validated_hit(client, store, &mut intent, hit)? {
                StepHitDisposition::ValidatedAdvance => continue,
                StepHitDisposition::Outcome(outcome) => return Ok(outcome),
            }
        }

        let start = intent.submitted_at_ledger_a;
        let end = u64::from(intent.last_ledger_seq);
        if !complete_ledgers_covers(&latest_head.complete_ledgers, start, end) {
            intent.status = TxIntentStatus::HistoryGapBlocked;
            store.upsert_tx_intent(&intent)?;
            return Err(StewardError::HistoryGap {
                start_ledger: start,
                end_ledger: end,
                complete_ledgers: latest_head.complete_ledgers,
            });
        }

        intent.status = TxIntentStatus::ExpiredConfirmed;
        store.upsert_tx_intent(&intent)?;
        let next_lls = u32::try_from(
            latest_head
                .validated_seq
                .saturating_add(u64::from(TESTNET_LAST_LEDGER_OFFSET)),
        )
        .map_err(|_| StewardError::Protocol("next LastLedgerSequence overflow".to_owned()))?;
        return Ok(ReconcileOutcome::NeedsAction {
            turn: intent.turn,
            step_idx: intent.step_idx,
            tx_kind: intent.tx_kind,
            action: ReconcileAction::ResignSameTickets {
                next_lls,
                outer_ticket: intent.tickets.outer_ticket,
                inner_tickets: intent.tickets.inner_tickets,
                inner_hashes: intent.inner_hashes,
                observed_validated_ledger: latest_head.validated_seq,
            },
        });
    }

    // Step 5: All steps reached `ValidatedSuccess` — enforce post-sweep `account_lines` parity gate!
    let expected_balances = req.expected_post_sweep_balances.as_ref().ok_or_else(|| {
        StewardError::Protocol(
            "Step 5 parity gate requires expected_post_sweep_balances before completing turn"
                .to_owned(),
        )
    })?;
    let verified_balances_json = verify_account_lines_parity_rpc(client, expected_balances)?;
    let settled_header = fetch_validated_head_header(client)?;

    let next_clock = if req.season_closes_after_turn {
        TableClockStateRow {
            phase: TableClockPhase::Completed,
            last_validated_ledger_index: clock
                .last_validated_ledger_index
                .max(settled_header.ledger_index),
            last_validated_ledger_hash: if settled_header.ledger_hash.is_empty() {
                clock.last_validated_ledger_hash.clone()
            } else {
                settled_header.ledger_hash.clone()
            },
            ..clock.clone()
        }
    } else {
        let next_turn = clock
            .turn
            .checked_add(1)
            .ok_or_else(|| StewardError::Protocol("turn number overflow".to_owned()))?;
        TableClockStateRow::new_turn(
            clock.table_id,
            next_turn,
            req.preset,
            settled_header.ledger_index,
            settled_header.close_time_ripple,
            settled_header.ledger_hash.clone(),
        )
    };

    let pins = vec![
        PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::AccountLinesSnapshot,
            record_key: post_sweep_snapshot_key(clock.turn),
            turn: clock.turn,
            ledger_index: settled_header.ledger_index,
            payload_json: verified_balances_json.to_string(),
        },
        PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::LedgerHeader,
            record_key: ledger_header_pin_key(settled_header.ledger_index),
            turn: clock.turn,
            ledger_index: settled_header.ledger_index,
            payload_json: settled_header.raw_header_json.to_string(),
        },
    ];
    store.pin_records_and_save_clock_state(&pins, &next_clock)?;
    let wal_checkpoint = store.checkpoint_truncate()?;

    Ok(ReconcileOutcome::TurnCompleted {
        completed_turn: clock.turn,
        next_turn: if req.season_closes_after_turn {
            None
        } else {
            Some(next_clock.turn)
        },
        settled_ledger_index: settled_header.ledger_index,
        wal_checkpoint,
    })
}

/// Derives the expected post-sweep `account_lines` balance snapshot offline from `archivist`
/// when `ArchivistEvent::TurnSwept { turn: settled_turn, .. }` is present and no later-turn
/// market actions exist yet.
///
/// Returns `Ok(Some((snapshot, season_closes_after_turn)))` when ready for Step 5 parity
/// verification, or `Ok(None)` when `settled_turn` has not yet been swept in `archivist`.
pub(crate) fn expected_account_lines_snapshot_from_archivist(
    archivist: &ArchivistMirror,
    settled_turn: u8,
) -> Result<Option<(AccountLinesBalanceSnapshot, bool)>, StewardError> {
    let swept_recorded = archivist
        .events()
        .iter()
        .any(|ev| matches!(ev, ArchivistEvent::TurnSwept { turn, .. } if *turn == settled_turn));
    if !swept_recorded {
        return Ok(None);
    }

    let mat = archivist.materialize()?;
    let state = mat.engine.state();
    let season_closes = matches!(
        state.phase,
        TurnPhase::AwaitingMandateReveal | TurnPhase::Completed
    );
    let at_post_sweep_boundary = if season_closes {
        state.turn == settled_turn
    } else {
        state.turn == settled_turn.saturating_add(1) && mat.turn_market_actions.is_empty()
    };
    if !at_post_sweep_boundary {
        return Ok(None);
    }

    let n = usize::from(state.spec.seat_count);
    let cred_currency = asset_currency_code(AssetId::Cred)?;
    let mut raw_currencies = Vec::with_capacity(n);
    let mut refined_currencies = Vec::with_capacity(n);
    for g in 0..state.spec.seat_count {
        raw_currencies.push(asset_currency_code(AssetId::Raw(g))?);
        refined_currencies.push(asset_currency_code(AssetId::Refined(g))?);
    }

    let mut seat_balances = BTreeMap::new();
    for (s_idx, seat_state) in state.seats.iter().enumerate().take(n) {
        let Some(addr) = mat.seat_addresses.get(s_idx) else {
            return Err(StewardError::ArchivistIntegrity(format!(
                "archivist missing seat address for seat {s_idx}"
            )));
        };
        let mut balances_milli = BTreeMap::new();
        balances_milli.insert(cred_currency.clone(), seat_state.cred);
        for g in 0..n {
            balances_milli.insert(raw_currencies[g].clone(), seat_state.raw[g]);
            balances_milli.insert(refined_currencies[g].clone(), seat_state.refined[g]);
        }
        seat_balances.insert(
            s_idx as u8,
            SeatBalanceExpectation {
                xrpl_address: addr.clone(),
                balances_milli,
            },
        );
    }

    Ok(Some((
        AccountLinesBalanceSnapshot {
            steward_address: mat.steward_address,
            seat_balances,
        },
        season_closes,
    )))
}

/// Queries paginated `account_lines(ledger_index="validated")` across every seat and Steward,
/// enforcing `0` milli-unit divergence against `expected` (including issuer conservation across
/// Steward's own trust lines), and returns a pinned JSON snapshot of the verified balances.
pub fn verify_account_lines_parity_rpc(
    client: &dyn XrplRpcClient,
    expected: &AccountLinesBalanceSnapshot,
) -> Result<Value, StewardError> {
    let mut expected_issuer_totals = BTreeMap::<String, Units>::new();
    let mut observed_seats_json = serde_json::Map::new();

    for (&seat_id, seat_exp) in &expected.seat_balances {
        let lines = query_account_lines_validated(client, &seat_exp.xrpl_address)?;
        let mut live_by_currency = BTreeMap::<String, Units>::new();
        for (peer_account, currency, balance_milli) in lines {
            if peer_account == expected.steward_address {
                *live_by_currency.entry(currency).or_insert(0) += balance_milli;
            }
        }

        // Check every expected currency on this seat.
        for (currency, &expected_milli) in &seat_exp.balances_milli {
            let observed_milli = live_by_currency.get(currency).copied().unwrap_or(0);
            if observed_milli != expected_milli {
                return Err(StewardError::BalanceDivergence {
                    target: format!("seat {seat_id}"),
                    currency: currency.clone(),
                    expected_milli,
                    observed_milli,
                });
            }
            *expected_issuer_totals.entry(currency.clone()).or_insert(0) -= observed_milli;
        }

        // Also reject any unexpected non-zero Steward-issued currency on this seat.
        for (currency, &observed_milli) in &live_by_currency {
            if !seat_exp.balances_milli.contains_key(currency) && observed_milli != 0 {
                return Err(StewardError::BalanceDivergence {
                    target: format!("seat {seat_id}"),
                    currency: currency.clone(),
                    expected_milli: 0,
                    observed_milli,
                });
            }
        }

        observed_seats_json.insert(
            seat_id.to_string(),
            json!({
                "xrpl_address": seat_exp.xrpl_address,
                "balances_milli": live_by_currency,
            }),
        );
    }

    // Verify exact issuer conservation on Steward's own `account_lines(validated=true)`.
    let steward_lines = query_account_lines_validated(client, &expected.steward_address)?;
    let mut observed_issuer_totals = BTreeMap::<String, Units>::new();
    for (_, currency, balance_milli) in steward_lines {
        *observed_issuer_totals.entry(currency).or_insert(0) += balance_milli;
    }
    for (currency, expected_total) in &expected_issuer_totals {
        let observed_total = observed_issuer_totals.get(currency).copied().unwrap_or(0);
        if observed_total != *expected_total {
            return Err(StewardError::BalanceDivergence {
                target: "steward".to_owned(),
                currency: currency.clone(),
                expected_milli: *expected_total,
                observed_milli: observed_total,
            });
        }
    }
    for (currency, &observed_total) in &observed_issuer_totals {
        if !expected_issuer_totals.contains_key(currency) && observed_total != 0 {
            return Err(StewardError::BalanceDivergence {
                target: "steward".to_owned(),
                currency: currency.clone(),
                expected_milli: 0,
                observed_milli: observed_total,
            });
        }
    }

    Ok(json!({
        "steward_address": expected.steward_address,
        "seats": observed_seats_json,
        "steward_issuer_totals_milli": observed_issuer_totals,
    }))
}

enum StepHitDisposition {
    ValidatedAdvance,
    Outcome(ReconcileOutcome),
}

struct ValidatedCandidateHit {
    outer_hash: String,
    ledger_index: u64,
    engine_result: String,
    raw_tx_reply: Value,
}

fn reconcile_validated_hit(
    client: &dyn XrplRpcClient,
    store: &StewardStore,
    intent: &mut XrplTxIntentRow,
    hit: ValidatedCandidateHit,
) -> Result<StepHitDisposition, StewardError> {
    let header_json = fetch_ledger_header_json_best_effort(client, hit.ledger_index)?;
    let outer_pin = PinnedLedgerRow {
        record_kind: PinnedLedgerRecordKind::TxReceipt,
        record_key: hit.outer_hash.clone(),
        turn: intent.turn,
        ledger_index: hit.ledger_index,
        payload_json: hit.raw_tx_reply.to_string(),
    };
    let header_pin = PinnedLedgerRow {
        record_kind: PinnedLedgerRecordKind::LedgerHeader,
        record_key: ledger_header_pin_key(hit.ledger_index),
        turn: intent.turn,
        ledger_index: hit.ledger_index,
        payload_json: header_json.to_string(),
    };

    if intent.tx_kind == "Batch" && intent.inner_hashes.is_empty() {
        return Err(StewardError::Storage(format!(
            "turn {} step {} Batch intent has empty inner_hashes",
            intent.turn, intent.step_idx
        )));
    }
    let is_batch = intent.tx_kind == "Batch" || !intent.inner_hashes.is_empty();
    if !is_batch {
        if hit.engine_result == "tesSUCCESS" {
            intent.status = TxIntentStatus::ValidatedSuccess;
            store.pin_records_and_update_tx_intent(&[outer_pin, header_pin], intent)?;
            return Ok(StepHitDisposition::ValidatedAdvance);
        }
        intent.status = TxIntentStatus::RejectedPermanent;
        store.pin_records_and_update_tx_intent(&[outer_pin, header_pin], intent)?;
        return Ok(StepHitDisposition::Outcome(
            ReconcileOutcome::StepRejectedPermanent {
                turn: intent.turn,
                step_idx: intent.step_idx,
                tx_kind: intent.tx_kind.clone(),
                outer_hash: hit.outer_hash,
                engine_result: hit.engine_result,
            },
        ));
    }

    // BatchV1_1 (`tfAllOrNothing`) reconciliation.
    if hit.engine_result != "tesSUCCESS" {
        intent.status = TxIntentStatus::RejectedPermanent;
        store.pin_records_and_update_tx_intent(&[outer_pin, header_pin], intent)?;
        return Ok(StepHitDisposition::Outcome(
            ReconcileOutcome::StepRejectedPermanent {
                turn: intent.turn,
                step_idx: intent.step_idx,
                tx_kind: intent.tx_kind.clone(),
                outer_hash: hit.outer_hash,
                engine_result: hit.engine_result,
            },
        ));
    }

    let mut inner_pins = Vec::with_capacity(intent.inner_hashes.len());
    let mut missing_inners = Vec::new();
    for inner_hash in &intent.inner_hashes {
        match client.lookup_tx(inner_hash) {
            Ok(inner_tx) => {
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
                    .unwrap_or_default();
                let inner_result = inner_tx
                    .get("meta")
                    .and_then(|m| m.get("TransactionResult"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let inner_ledger = inner_tx
                    .get("ledger_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(hit.ledger_index);
                if !validated
                    || !parent_id.eq_ignore_ascii_case(&hit.outer_hash)
                    || inner_result != "tesSUCCESS"
                {
                    return Err(StewardError::BatchInnerFailed {
                        outer_hash: hit.outer_hash,
                        inner_hash: inner_hash.clone(),
                        detail: format!(
                            "validated={validated} parent={parent_id} result={inner_result}"
                        ),
                    });
                }
                inner_pins.push(PinnedLedgerRow {
                    record_kind: PinnedLedgerRecordKind::BatchInnerReceipt,
                    record_key: inner_hash.clone(),
                    turn: intent.turn,
                    ledger_index: inner_ledger,
                    payload_json: inner_tx.to_string(),
                });
            }
            Err(err) if is_tx_not_found(&err) => {
                missing_inners.push(inner_hash.clone());
            }
            Err(err) => return Err(err),
        }
    }

    if missing_inners.is_empty() {
        let mut all_pins = Vec::with_capacity(inner_pins.len() + 2);
        all_pins.push(outer_pin);
        all_pins.extend(inner_pins);
        all_pins.push(header_pin);
        intent.status = TxIntentStatus::ValidatedSuccess;
        store.pin_records_and_update_tx_intent(&all_pins, intent)?;
        return Ok(StepHitDisposition::ValidatedAdvance);
    }

    if inner_pins.is_empty() && missing_inners.len() == intent.inner_hashes.len() {
        // Outer `BatchV1_1` validated `tesSUCCESS` while `tfAllOrNothing` reverted all inner legs!
        if !intent.reverted_outer_hashes.contains(&hit.outer_hash) {
            intent.reverted_outer_hashes.push(hit.outer_hash.clone());
        }
        intent.status = TxIntentStatus::OuterRevertedInnerRolledBack;
        store.pin_records_and_update_tx_intent(&[outer_pin, header_pin], intent)?;

        let pre_key = pre_step_snapshot_key(intent.turn, intent.step_idx);
        let pre_pin = store
            .load_pinned_ledger_record(PinnedLedgerRecordKind::PreStepAccountLines, &pre_key)?
            .ok_or_else(|| {
                StewardError::ArchivistIntegrity(format!(
                    "missing pinned PreStepAccountLines snapshot `{pre_key}` required to verify BatchV1_1 inner revert"
                ))
            })?;
        let pre_snapshot: AccountLinesBalanceSnapshot = serde_json::from_str(&pre_pin.payload_json)
            .map_err(|e| {
                StewardError::ArchivistIntegrity(format!(
                    "corrupt PreStepAccountLines snapshot `{pre_key}`: {e}"
                ))
            })?;
        let _ = verify_account_lines_parity_rpc(client, &pre_snapshot)?;

        return Ok(StepHitDisposition::Outcome(ReconcileOutcome::NeedsAction {
            turn: intent.turn,
            step_idx: intent.step_idx,
            tx_kind: intent.tx_kind.clone(),
            action: ReconcileAction::ReplaceOuterTicket {
                reverted_outer_hash: hit.outer_hash,
                burned_outer_ticket: intent.tickets.outer_ticket,
                preserved_inner_tickets: intent.tickets.inner_tickets.clone(),
                preserved_inner_hashes: intent.inner_hashes.clone(),
            },
        }));
    }

    let first_missing = missing_inners.into_iter().next().unwrap_or_default();
    Err(StewardError::BatchInnerFailed {
        outer_hash: hit.outer_hash,
        inner_hash: first_missing,
        detail: "partial tfAllOrNothing inner state detected during startup reconciliation"
            .to_owned(),
    })
}

fn effective_candidate_hashes(intent: &XrplTxIntentRow) -> Vec<String> {
    let mut out = intent.candidate_outer_hashes.clone();
    if !intent.precomputed_outer_hash.is_empty() && !out.contains(&intent.precomputed_outer_hash) {
        out.push(intent.precomputed_outer_hash.clone());
    }
    out
}

fn find_validated_candidate_full(
    client: &dyn XrplRpcClient,
    candidate_hashes: &[String],
    excluded_reverted_hashes: &[String],
) -> Result<Option<ValidatedCandidateHit>, StewardError> {
    for hash in candidate_hashes.iter().rev() {
        if excluded_reverted_hashes
            .iter()
            .any(|ex| ex.eq_ignore_ascii_case(hash))
        {
            continue;
        }
        match client.lookup_tx(hash) {
            Ok(tx_reply) => {
                let validated = tx_reply
                    .get("validated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if validated {
                    let ledger_index = tx_reply
                        .get("ledger_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let engine_result = tx_reply
                        .get("meta")
                        .and_then(|m| m.get("TransactionResult"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned();
                    return Ok(Some(ValidatedCandidateHit {
                        outer_hash: hash.clone(),
                        ledger_index,
                        engine_result,
                        raw_tx_reply: tx_reply,
                    }));
                }
            }
            Err(err) if is_tx_not_found(&err) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

fn is_tx_not_found(err: &StewardError) -> bool {
    matches!(
        err,
        StewardError::Ledger(LedgerError::Rpc { error, .. })
            | StewardError::StandAlone(StandAloneError::Rpc { error, .. })
            if error == "txnNotFound" || error == "lgrNotFound"
    )
}

fn probe_authority_exists(
    client: &dyn XrplRpcClient,
    steward_address: &str,
) -> Result<bool, StewardError> {
    match client.rpc_call(
        "account_info",
        json!({
            "account": steward_address,
            "ledger_index": "validated"
        }),
    ) {
        Ok(_) => Ok(true),
        Err(StewardError::Ledger(LedgerError::Rpc { error, .. }))
        | Err(StewardError::StandAlone(StandAloneError::Rpc { error, .. }))
            if error == "actNotFound" =>
        {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

struct ServerHead {
    validated_seq: u64,
    complete_ledgers: String,
}

fn query_server_identity_and_head(
    client: &dyn XrplRpcClient,
    expected_network_id: u32,
) -> Result<ServerHead, StewardError> {
    let reply = client.rpc_call("server_info", json!({}))?;
    let info = reply
        .get("info")
        .ok_or_else(|| StewardError::Protocol("server_info missing info object".to_owned()))?;
    let observed_network_id = info
        .get("network_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    if observed_network_id != Some(expected_network_id) {
        return Err(StewardError::Protocol(format!(
            "server_info network_id {:?} does not match expected {expected_network_id}",
            observed_network_id
        )));
    }
    let complete_ledgers = info
        .get("complete_ledgers")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(seq) = info
        .get("validated_ledger")
        .and_then(|v| v.get("seq"))
        .and_then(Value::as_u64)
    {
        return Ok(ServerHead {
            validated_seq: seq,
            complete_ledgers,
        });
    }
    let head = fetch_validated_head_header(client)?;
    Ok(ServerHead {
        validated_seq: head.ledger_index,
        complete_ledgers,
    })
}

fn query_genesis_hash_if_available(client: &dyn XrplRpcClient) -> Option<String> {
    let reply = client
        .rpc_call(
            "ledger",
            json!({
                "ledger_index": 1,
                "transactions": false,
                "expand": false
            }),
        )
        .ok()?;
    reply
        .get("ledger")
        .and_then(|l| l.get("ledger_hash"))
        .or_else(|| reply.get("ledger_hash"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

struct ValidatedHeaderInfo {
    ledger_index: u64,
    ledger_hash: String,
    close_time_ripple: u64,
    raw_header_json: Value,
}

fn fetch_validated_head_header(
    client: &dyn XrplRpcClient,
) -> Result<ValidatedHeaderInfo, StewardError> {
    let reply = client.rpc_call(
        "ledger",
        json!({
            "ledger_index": "validated",
            "transactions": false,
            "expand": false
        }),
    )?;
    let ledger = reply.get("ledger").unwrap_or(&reply);
    let ledger_index = parse_json_u64(ledger, "ledger_index")
        .or_else(|| parse_json_u64(&reply, "ledger_index"))
        .ok_or_else(|| {
            StewardError::Protocol("validated ledger reply missing ledger_index".to_owned())
        })?;
    let close_time_ripple = parse_json_u64(ledger, "close_time").ok_or_else(|| {
        StewardError::Protocol("validated ledger reply missing close_time".to_owned())
    })?;
    let ledger_hash = ledger
        .get("ledger_hash")
        .or_else(|| reply.get("ledger_hash"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(ValidatedHeaderInfo {
        ledger_index,
        ledger_hash,
        close_time_ripple,
        raw_header_json: ledger.clone(),
    })
}

fn fetch_ledger_header_json_best_effort(
    client: &dyn XrplRpcClient,
    ledger_index: u64,
) -> Result<Value, StewardError> {
    let req = if ledger_index > 0 {
        json!({
            "ledger_index": ledger_index,
            "transactions": false,
            "expand": false
        })
    } else {
        json!({
            "ledger_index": "validated",
            "transactions": false,
            "expand": false
        })
    };
    match client.rpc_call("ledger", req) {
        Ok(reply) => Ok(reply.get("ledger").cloned().unwrap_or(reply)),
        Err(err) if is_tx_not_found(&err) => Ok(json!({
            "ledger_index": ledger_index,
            "pinned_fallback": true
        })),
        Err(err) => Err(err),
    }
}

fn query_account_lines_validated(
    client: &dyn XrplRpcClient,
    address: &str,
) -> Result<Vec<(String, String, Units)>, StewardError> {
    let mut out = Vec::new();
    let mut marker: Option<Value> = None;
    for _ in 0..64 {
        let mut req = json!({
            "account": address,
            "ledger_index": "validated",
            "limit": 400
        });
        if let Some(m) = marker.take()
            && let Some(obj) = req.as_object_mut()
        {
            obj.insert("marker".to_owned(), m);
        }
        let reply = client.rpc_call("account_lines", req)?;
        let Some(lines) = reply.get("lines").and_then(Value::as_array) else {
            return Err(StewardError::Protocol(format!(
                "account_lines reply for {address} missing lines array"
            )));
        };
        for item in lines {
            let peer = item
                .get("account")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("trust line missing account".to_owned()))?;
            let currency = item
                .get("currency")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("trust line missing currency".to_owned()))?;
            let bal_str = item
                .get("balance")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("trust line missing balance".to_owned()))?;
            let bal_milli = parse_iou_milli_exact(bal_str)?;
            out.push((peer.to_owned(), currency.to_owned(), bal_milli));
        }
        match reply.get("marker").cloned().filter(|v| !v.is_null()) {
            Some(next) => marker = Some(next),
            None => return Ok(out),
        }
    }
    Err(StewardError::Protocol(format!(
        "account_lines pagination exceeded 64 pages for {address}"
    )))
}

fn parse_json_u64(obj: &Value, key: &str) -> Option<u64> {
    obj.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;

    use league_core::{
        DRAND_QUICKNET_GENESIS_UNIX, DrandSchedule, SealedOrderBundle, SeatIdentity, TableId,
        TableSpec, UNIT_SCALE, XRPL_RIPPLE_EPOCH_UNIX,
    };
    use league_ledger::TESTNET_NETWORK_ID;
    use league_ledger::client::{Testnet, Transport};
    use league_relay::{
        LocalKeyStore, REMOTE_JOIN_DOMAIN_TAG, REMOTE_MARKET_ACTION_DOMAIN_TAG,
        REMOTE_TURN_BUNDLE_DOMAIN_TAG, SignedJoinRequest, SignedMarketActionRequest,
        SignedTurnSubmissionRequest, UnsignedWhisperEnvelope, remote_join_signing_bytes,
        remote_market_action_signing_bytes, remote_turn_bundle_signing_bytes,
    };
    use league_seat_types::{AssetId, IntentHeader, MarketAction, OfferProposal, OfferSide};
    use league_standalone::STANDALONE_NETWORK_ID;
    use league_standalone::client::StandAlone;

    use super::*;
    use crate::steward::GameTableSteward;
    use crate::steward::tests::ScriptedXrplNode;
    use crate::store::{TxIntentTickets, WhisperStatus};
    use crate::table_server::{StewardTableConfig, StewardTableCoordinator};

    fn must<T, E: std::fmt::Display>(res: Result<T, E>, label: &str) -> T {
        res.unwrap_or_else(|e| panic!("{label}: {e}"))
    }

    struct ScriptedRpc<F>(RefCell<F>);
    impl<F: FnMut(&str, &str, &Value) -> Result<Value, String>> Transport for ScriptedRpc<F> {
        fn post(&self, url: &str, body: &Value) -> Result<Value, String> {
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = body
                .get("params")
                .and_then(|p| p.get(0))
                .cloned()
                .unwrap_or_else(|| json!({}));
            (self.0.borrow_mut())(url, method, &params)
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ml_reconcile_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");
        dir
    }

    fn sample_balances(seat0_cred: Units, seat1_cred: Units) -> AccountLinesBalanceSnapshot {
        let mut seat_balances = BTreeMap::new();
        seat_balances.insert(
            0,
            SeatBalanceExpectation {
                xrpl_address: "rSeatZero000000000000000000".to_owned(),
                balances_milli: BTreeMap::from([("CRED".to_owned(), seat0_cred)]),
            },
        );
        seat_balances.insert(
            1,
            SeatBalanceExpectation {
                xrpl_address: "rSeatOne0000000000000000000".to_owned(),
                balances_milli: BTreeMap::from([("CRED".to_owned(), seat1_cred)]),
            },
        );
        AccountLinesBalanceSnapshot {
            steward_address: "rStewardIssuer0000000000000".to_owned(),
            seat_balances,
        }
    }

    fn format_milli_signed(milli: Units) -> String {
        let neg = milli < 0;
        let abs = milli.unsigned_abs();
        let whole = abs / 1_000;
        let frac = abs % 1_000;
        if neg {
            format!("-{whole}.{frac:03}")
        } else {
            format!("{whole}.{frac:03}")
        }
    }

    fn account_lines_reply_for_snapshot(
        snap: &AccountLinesBalanceSnapshot,
        account: &str,
    ) -> Value {
        if account == snap.steward_address {
            let mut lines = Vec::new();
            for seat in snap.seat_balances.values() {
                for (cur, &milli) in &seat.balances_milli {
                    lines.push(json!({
                        "account": seat.xrpl_address,
                        "currency": cur,
                        "balance": format_milli_signed(-milli),
                    }));
                }
            }
            return json!({ "result": { "status": "success", "lines": lines } });
        }
        for seat in snap.seat_balances.values() {
            if seat.xrpl_address == account {
                let mut lines = Vec::new();
                for (cur, &milli) in &seat.balances_milli {
                    lines.push(json!({
                        "account": snap.steward_address,
                        "currency": cur,
                        "balance": format_milli_signed(milli),
                    }));
                }
                return json!({ "result": { "status": "success", "lines": lines } });
            }
        }
        json!({ "result": { "status": "success", "lines": [] } })
    }

    fn testnet_info(seq: u64, complete_ledgers: &str) -> Value {
        json!({
            "result": {
                "status": "success",
                "info": {
                    "network_id": TESTNET_NETWORK_ID,
                    "complete_ledgers": complete_ledgers,
                    "validated_ledger": { "seq": seq, "hash": "FF".repeat(32) }
                }
            }
        })
    }

    fn vendored_quicknet_sig(round: u64) -> Result<Vec<u8>, StewardError> {
        #[derive(Deserialize)]
        struct V {
            round: u64,
            signature: String,
        }
        #[derive(Deserialize)]
        struct F {
            beacons: Vec<V>,
        }
        let vf: F = serde_json::from_str(include_str!(
            "../../league-core/tests/vectors/drand_quicknet_vectors.json"
        ))
        .map_err(|e| StewardError::Protocol(format!("bad drand vec: {e}")))?;
        let entry = vf
            .beacons
            .into_iter()
            .find(|b| b.round == round)
            .ok_or_else(|| StewardError::Protocol(format!("missing round {round}")))?;
        hex::decode(entry.signature).map_err(|e| StewardError::Protocol(format!("bad hex: {e}")))
    }

    /// Drill 1: Abrupt crash immediately after the final seat's early-advance `turn_bundles`
    /// commit on a real on-disk SQLite WAL database -> reopen recovers exact
    /// `effective_t_commit_close_unix`, `seats`, `seq_watermarks`, and `whispers` with zero timer
    /// reset, and completes the early-advanced turn cleanly.
    #[test]
    fn drill1_crash_after_early_advance_commit_recovers_exact_cutoff_watermarks_and_whispers() {
        let root = temp_dir("drill1_early_advance");
        let db_path = root.join("steward.sqlite3");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node.clone()),
            "client",
        );
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (mut spec, deal) = must(
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(8801), 4, 17, schedule),
            "spec",
        );
        for (idx, s) in spec.seats.iter_mut().enumerate() {
            s.initial_cred = 100 * UNIT_SCALE;
            s.identity = if idx < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
        }
        let steward = must(GameTableSteward::bootstrap(&client, spec, 17, deal), "boot");
        let store = must(StewardStore::open(&db_path), "open wal db");
        let cfg = StewardTableConfig {
            network_id: STANDALONE_NETWORK_ID,
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            commodities: None,
        };
        let mut coord = must(
            StewardTableCoordinator::with_store(steward, cfg.clone(), vendored_quicknet_sig, store),
            "coord with store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&root.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(8801), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(8801),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(8801), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(8801),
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

        // Seat 0 posts a Phase-1 market action (market_seq = 1) and sends 2 whispers:
        // Tick 1 whisper gets delivered via on_validated_ledger; Tick 2 whisper stays Queued!
        let m_action = MarketAction::PostOffer {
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
        let m_payload = must(
            remote_market_action_signing_bytes(TableId(8801), 1, 0, 1, &m_action),
            "m payload",
        );
        let m_sig = must(
            stores[0].sign_domain_bytes(
                TableId(8801),
                0,
                REMOTE_MARKET_ACTION_DOMAIN_TAG,
                &m_payload,
            ),
            "m sig",
        );
        must(
            coord
                .handle_market_action(&SignedMarketActionRequest {
                    table_id: TableId(8801),
                    turn: 1,
                    seat: 0,
                    seq: 1,
                    action: m_action,
                    signature: m_sig,
                })
                .map_err(|(c, m)| format!("{c}: {m}")),
            "market action",
        );

        let w1 = must(
            stores[0].sign_whisper(&UnsignedWhisperEnvelope {
                table_id: TableId(8801),
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Sell,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: 1_200,
                    domain_id: None,
                },
                untrusted_body: "tick 1 delivered whisper".to_owned(),
            }),
            "sign w1",
        );
        must(
            coord
                .handle_whisper_submit(&must(serde_json::to_value(&w1), "w1 json"))
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit w1",
        );

        let open_unix = coord.clock_state().open_close_time_unix;
        let orig_cancel_lock = coord.clock_state().t_cancel_lock_unix;
        let orig_commit_close = coord.clock_state().t_commit_close_unix;
        assert_eq!(orig_cancel_lock, open_unix + 150);
        assert_eq!(orig_commit_close, open_unix + 600);

        // Advance ledger to Tick 1 (+60s): atomically promotes w1 -> Delivered & next_whisper_tick -> 2.
        let rel1 = must(coord.on_validated_ledger(open_unix + 60), "tick 1");
        assert_eq!(rel1.len(), 1);
        assert_eq!(coord.next_whisper_tick(), 2);

        // Queue a Tick 2 whisper (remains Queued across crash!).
        let w2 = must(
            stores[0].sign_whisper(&UnsignedWhisperEnvelope {
                table_id: TableId(8801),
                turn: 1,
                sub_round: 2,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 2,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Sell,
                    good: AssetId::Raw(0),
                    whole_units: 2,
                    unit_price_cred: 1_300,
                    domain_id: None,
                },
                untrusted_body: "tick 2 still queued across crash".to_owned(),
            }),
            "sign w2",
        );
        must(
            coord
                .handle_whisper_submit(&must(serde_json::to_value(&w2), "w2 json"))
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit w2",
        );

        // Advance validated ledger to +120s (early, well before +600s deadline), submit seats 0..3
        // via accept_turn_bundle_without_settling so seat 3 atomically commits both its bundle and
        // effective_t_commit_close_unix in one SQLite COMMIT, then CRASH before settling!
        for seat in 0..4_u8 {
            let bundle = SealedOrderBundle::default();
            let b_payload = must(
                remote_turn_bundle_signing_bytes(TableId(8801), 1, seat, &bundle),
                "bundle payload",
            );
            let b_sig = must(
                stores[usize::from(seat)].sign_domain_bytes(
                    TableId(8801),
                    seat,
                    REMOTE_TURN_BUNDLE_DOMAIN_TAG,
                    &b_payload,
                ),
                "bundle sig",
            );
            let ready = must(
                coord
                    .accept_turn_bundle_without_settling(&SignedTurnSubmissionRequest {
                        table_id: TableId(8801),
                        turn: 1,
                        seat,
                        bundle,
                        signature: b_sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "accept bundle",
            );
            assert_eq!(ready, seat == 3);
        }

        let expected_effective_cutoff = coord.clock_state().effective_t_commit_close_unix;
        assert!(expected_effective_cutoff.is_some());
        assert!(expected_effective_cutoff.unwrap_or(u64::MAX) < orig_commit_close);

        // Snapshot steward archivist + keyring as on-disk boot state, then ABRUPTLY DROP coord!
        let archivist_bytes = must(
            coord.steward().archivist().to_json_bytes(),
            "archivist bytes",
        );
        let keyring = must(coord.steward().keyring_clone(), "keyring");
        let reserve_pool = coord.steward().reserve_pool().clone();
        let prev_ledger = coord.clock_state().last_validated_ledger_index;
        drop(coord);

        // REOPEN from disk SQLite WAL file without resetting turn timers!
        let reopened_store = must(StewardStore::open(&db_path), "reopen wal");
        assert_eq!(
            must(
                reopened_store.list_whispers(Some(1), Some(WhisperStatus::Delivered)),
                "del"
            )
            .len(),
            1
        );
        assert_eq!(
            must(
                reopened_store.list_whispers(Some(1), Some(WhisperStatus::Queued)),
                "q"
            )
            .len(),
            1
        );
        let recovered_steward = must(
            GameTableSteward::from_archivist_bytes(
                &client,
                &archivist_bytes,
                keyring,
                reserve_pool,
                prev_ledger,
            ),
            "recover steward",
        );
        let mut recovered = must(
            StewardTableCoordinator::restore_from_store(
                recovered_steward,
                cfg,
                vendored_quicknet_sig,
                reopened_store,
            ),
            "restore coordinator",
        );

        // Zero timer reset: exact open_close_time_unix, t_cancel_lock_unix, t_commit_close_unix,
        // and atomic early-advance effective_t_commit_close_unix survived crash intact!
        assert_eq!(recovered.clock_state().open_close_time_unix, open_unix);
        assert_eq!(recovered.clock_state().t_cancel_lock_unix, orig_cancel_lock);
        assert_eq!(
            recovered.clock_state().t_commit_close_unix,
            orig_commit_close
        );
        assert_eq!(
            recovered.clock_state().effective_t_commit_close_unix,
            expected_effective_cutoff
        );
        assert_eq!(recovered.next_whisper_tick(), 2);
        assert_eq!(recovered.submitted_seat_count(), 4);
        let snap1 = must(recovered.snapshot_for_seat(1), "snap1");
        assert_eq!(snap1.whisper_inbox.messages.len(), 1);
        assert_eq!(snap1.whisper_inbox.pending_in_window, 1);

        // Settling via check_clock_and_maybe_advance() completes Turn 1 as early-advanced, flushes
        // the queued Tick 2 whisper, opens Turn 2, and truncates WAL cleanly!
        assert!(must(
            recovered.check_clock_and_maybe_advance(),
            "settle recovered early turn"
        ));
        assert_eq!(recovered.steward().turn(), 2);
        assert_eq!(recovered.early_advanced_turns(), &[1]);
        assert_eq!(
            must(recovered.snapshot_for_seat(1), "snap1 post")
                .whisper_inbox
                .messages
                .len(),
            2
        );

        // Replaying old market_seq = 1 on Turn 2 after crash is STILL refused (409 non-monotonic),
        // proving `seq_watermarks.market_seq` survived crash & turn transition; seq = 2 succeeds!
        let make_t2_market = |ks: &mut LocalKeyStore, seq: u64| {
            let act = MarketAction::PostOffer {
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
            let payload = must(
                remote_market_action_signing_bytes(TableId(8801), 2, 0, seq, &act),
                "t2 m payload",
            );
            let sig = must(
                ks.sign_domain_bytes(TableId(8801), 0, REMOTE_MARKET_ACTION_DOMAIN_TAG, &payload),
                "t2 m sig",
            );
            SignedMarketActionRequest {
                table_id: TableId(8801),
                turn: 2,
                seat: 0,
                seq,
                action: act,
                signature: sig,
            }
        };
        let dup_err = recovered
            .handle_market_action(&make_t2_market(&mut stores[0], 1))
            .err();
        assert_eq!(dup_err.as_ref().map(|e| e.0), Some(409));
        assert!(
            dup_err
                .as_ref()
                .is_some_and(|e| e.1.contains("non-monotonic")),
            "expected non-monotonic market seq refusal, got {dup_err:?}"
        );
        assert!(
            recovered
                .handle_market_action(&make_t2_market(&mut stores[0], 2))
                .is_ok()
        );
        let store_ref = recovered
            .store()
            .unwrap_or_else(|| panic!("expected attached store"));
        assert_eq!(
            must(store_ref.get_seq_watermark(0), "wm0").map(|w| w.market_seq),
            Some(2)
        );
        assert!(recovered.into_store().is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Drill 2: Crash mid-`Settling(t)` covering:
    /// (a) in-flight candidate `L_val <= LLS` -> idempotent `ResubmitExistingBlob` (same blob/tickets),
    /// (b) outer `tesSUCCESS` / inner reverted `BatchV1_1` -> verifies pre-step `account_lines`,
    ///     records dead outer hash, preserves `T_1..T_k`, returns `ReplaceOuterTicket` (and fails
    ///     closed on 1-milli-unit pre-step divergence!),
    /// (c) expired `tefMAX_LEDGER` across continuous vs gapped `complete_ledgers` (`HistoryGap`
    ///     blocks on gap; continuous coverage returns `ResignSameTickets { next_lls: L_val + 6 }`!).
    #[test]
    fn drill2_mid_settling_inflight_batch_revert_and_expiry_vs_history_gap() {
        let root = temp_dir("drill2_settling");
        let db_path = root.join("drill2.sqlite3");

        let pre_snap = sample_balances(100_000, 100_000);
        let outer_h1 = "A1".repeat(32);
        let inner_h1 = "B1".repeat(32);
        let inner_h2 = "B2".repeat(32);

        // Seed on-disk SQLite WAL in Settling(3) with Batch intent step 0 + pre-step balance pin.
        {
            let store = must(StewardStore::open(&db_path), "open drill2 db");
            let mut clock = TableClockStateRow::new_turn(
                TableId(8802),
                3,
                TurnPacePreset::SeasonMode,
                16_000,
                815_000_000,
                "10".repeat(32),
            );
            clock.phase = TableClockPhase::Settling;
            clock.last_validated_ledger_index = 16_050;
            must(store.save_table_clock_state(&clock), "save clock");
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 3,
                    step_idx: 0,
                    tx_kind: "Batch".to_owned(),
                    tickets: TxIntentTickets {
                        outer_ticket: Some(500),
                        inner_tickets: vec![501, 502],
                    },
                    precomputed_outer_hash: outer_h1.clone(),
                    inner_hashes: vec![inner_h1.clone(), inner_h2.clone()],
                    candidate_outer_hashes: vec![outer_h1.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "AABBCCDD".to_owned(),
                    submitted_at_ledger_a: 16_050,
                    last_ledger_seq: 16_056,
                    fee_drops: 180,
                    status: TxIntentStatus::Submitted,
                }),
                "seed intent",
            );
            must(
                store.pin_ledger_record(&PinnedLedgerRow {
                    record_kind: PinnedLedgerRecordKind::PreStepAccountLines,
                    record_key: pre_step_snapshot_key(3, 0),
                    turn: 3,
                    ledger_index: 16_050,
                    payload_json: must(serde_json::to_string(&pre_snap), "pre snap json"),
                }),
                "pin pre step",
            );
        }

        // (a) Reopen after crash while L_val = 16_054 <= LLS = 16_056: idempotently resubmits exact blob!
        {
            let store = must(StewardStore::open(&db_path), "reopen 2a");
            let submitted_blobs = RefCell::new(Vec::<String>::new());
            let rpc = ScriptedRpc(RefCell::new(|_url: &str, method: &str, params: &Value| {
                match method {
                    "server_info" => Ok(testnet_info(16_054, "15000-16054")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    "submit" => {
                        submitted_blobs
                            .borrow_mut()
                            .push(params["tx_blob"].as_str().unwrap_or_default().to_owned());
                        Ok(json!({ "result": { "engine_result": "terQUEUED" } }))
                    }
                    other => Err(format!("unexpected 2a {other}")),
                }
            }));
            let client = must(
                Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
                "client 2a",
            );
            let outcome = must(
                reconcile_on_startup(
                    &client,
                    &store,
                    &ReconcileRequest {
                        steward_address: pre_snap.steward_address.clone(),
                        expected_network_id: TESTNET_NETWORK_ID,
                        previous_genesis_hash: None,
                        preset: TurnPacePreset::SeasonMode,
                        expected_post_sweep_balances: None,
                        auto_resubmit_in_flight: true,
                        season_closes_after_turn: false,
                    },
                ),
                "reconcile 2a",
            );
            assert_eq!(
                outcome,
                ReconcileOutcome::NeedsAction {
                    turn: 3,
                    step_idx: 0,
                    tx_kind: "Batch".to_owned(),
                    action: ReconcileAction::ResubmitExistingBlob {
                        signed_blob: "AABBCCDD".to_owned(),
                        last_ledger_seq: 16_056,
                        observed_validated_ledger: 16_054,
                        resubmitted: true,
                        preliminary_result: Some("terQUEUED".to_owned()),
                    },
                }
            );
            assert_eq!(submitted_blobs.borrow().as_slice(), &["AABBCCDD"]);
        }

        // (b) Crash again; outer H1 validated tesSUCCESS while both inner hashes return txnNotFound!
        //     First verify divergence on pre-step balance check FAILS CLOSED, then verify exact
        //     pre-step parity returns ReplaceOuterTicket preserving T_1=501, T_2=502!
        {
            let store = must(StewardStore::open(&db_path), "reopen 2b diverge");
            let diverged_snap = sample_balances(99_999, 100_000);
            let outer_h1_c = outer_h1.clone();
            let rpc_div = ScriptedRpc(RefCell::new(
                move |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info(16_055, "15000-16055")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "ledger" => Ok(
                        json!({ "result": { "status": "success", "ledger": { "ledger_index": 16_055, "close_time": 815_000_050 } } }),
                    ),
                    "account_lines" => Ok(account_lines_reply_for_snapshot(
                        &diverged_snap,
                        params["account"].as_str().unwrap_or_default(),
                    )),
                    "tx" => {
                        let h = params["transaction"].as_str().unwrap_or_default();
                        if h == outer_h1_c {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 16_055,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        }
                    }
                    other => Err(format!("unexpected 2b div {other}")),
                },
            ));
            let client_div = must(
                Testnet::with_transport(rpc_div, "https://s.altnet", "https://faucet"),
                "client 2b div",
            );
            let err = reconcile_on_startup(
                &client_div,
                &store,
                &ReconcileRequest {
                    steward_address: pre_snap.steward_address.clone(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::SeasonMode,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: false,
                },
            );
            assert!(
                matches!(
                    err,
                    Err(StewardError::BalanceDivergence {
                        expected_milli: 100_000,
                        observed_milli: 99_999,
                        ..
                    })
                ),
                "expected pre-step BalanceDivergence, got {err:?}"
            );

            // Reset reverted_outer_hashes for clean healthy pre-step check -> ReplaceOuterTicket!
            let mut intent = must(store.load_tx_intent(3, 0), "load intent")
                .unwrap_or_else(|| panic!("missing intent"));
            intent.reverted_outer_hashes.clear();
            intent.status = TxIntentStatus::Submitted;
            must(store.upsert_tx_intent(&intent), "reset intent");

            let outer_h1_ok = outer_h1.clone();
            let pre_snap_ok = pre_snap.clone();
            let rpc_ok = ScriptedRpc(RefCell::new(
                move |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info(16_055, "15000-16055")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "ledger" => Ok(
                        json!({ "result": { "status": "success", "ledger": { "ledger_index": 16_055, "close_time": 815_000_050 } } }),
                    ),
                    "account_lines" => Ok(account_lines_reply_for_snapshot(
                        &pre_snap_ok,
                        params["account"].as_str().unwrap_or_default(),
                    )),
                    "tx" => {
                        let h = params["transaction"].as_str().unwrap_or_default();
                        if h == outer_h1_ok {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 16_055,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        }
                    }
                    other => Err(format!("unexpected 2b ok {other}")),
                },
            ));
            let client_ok = must(
                Testnet::with_transport(rpc_ok, "https://s.altnet", "https://faucet"),
                "client 2b ok",
            );
            let outcome = must(
                reconcile_on_startup(
                    &client_ok,
                    &store,
                    &ReconcileRequest {
                        steward_address: pre_snap.steward_address.clone(),
                        expected_network_id: TESTNET_NETWORK_ID,
                        previous_genesis_hash: None,
                        preset: TurnPacePreset::SeasonMode,
                        expected_post_sweep_balances: None,
                        auto_resubmit_in_flight: false,
                        season_closes_after_turn: false,
                    },
                ),
                "reconcile 2b ok",
            );
            assert_eq!(
                outcome,
                ReconcileOutcome::NeedsAction {
                    turn: 3,
                    step_idx: 0,
                    tx_kind: "Batch".to_owned(),
                    action: ReconcileAction::ReplaceOuterTicket {
                        reverted_outer_hash: outer_h1.clone(),
                        burned_outer_ticket: Some(500),
                        preserved_inner_tickets: vec![501, 502],
                        preserved_inner_hashes: vec![inner_h1.clone(), inner_h2.clone()],
                    },
                }
            );
            let stored = must(store.load_tx_intent(3, 0), "load post revert")
                .unwrap_or_else(|| panic!("missing intent"));
            assert_eq!(stored.status, TxIntentStatus::OuterRevertedInnerRolledBack);
            assert_eq!(stored.reverted_outer_hashes, vec![outer_h1.clone()]);
        }

        // (c) Caller allocated fresh outer ticket 505 -> candidate H2 submitted at A=16_060..LLS=16_066,
        //     then crashed past LLS (L_val = 16_070).
        //     1) Gapped complete_ledgers "16063-16070" -> HistoryGapBlocked + Err(HistoryGap)!
        //     2) Continuous complete_ledgers "16000-16070" -> ExpiredConfirmed + ResignSameTickets { next_lls: 16_076 }!
        let outer_h2 = "A2".repeat(32);
        {
            let store = must(StewardStore::open(&db_path), "reopen 2c");
            let mut intent = must(store.load_tx_intent(3, 0), "load for 2c")
                .unwrap_or_else(|| panic!("missing intent"));
            intent.tickets.outer_ticket = Some(505);
            intent.precomputed_outer_hash = outer_h2.clone();
            intent.candidate_outer_hashes.push(outer_h2.clone());
            intent.submitted_at_ledger_a = 16_060;
            intent.last_ledger_seq = 16_066;
            intent.status = TxIntentStatus::Submitted;
            must(store.upsert_tx_intent(&intent), "save h2");

            // Gapped complete_ledgers -> fails closed with HistoryGap!
            let rpc_gap = ScriptedRpc(RefCell::new(|_url: &str, method: &str, _params: &Value| {
                match method {
                    "server_info" => Ok(testnet_info(16_070, "16063-16070")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    other => Err(format!("unexpected 2c gap {other}")),
                }
            }));
            let client_gap = must(
                Testnet::with_transport(rpc_gap, "https://s.altnet", "https://faucet"),
                "client gap",
            );
            let gap_res = reconcile_on_startup(
                &client_gap,
                &store,
                &ReconcileRequest {
                    steward_address: pre_snap.steward_address.clone(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::SeasonMode,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: false,
                },
            );
            assert!(matches!(
                gap_res,
                Err(StewardError::HistoryGap {
                    start_ledger: 16_060,
                    end_ledger: 16_066,
                    ..
                })
            ));
            assert_eq!(
                must(store.load_tx_intent(3, 0), "load gap").map(|r| r.status),
                Some(TxIntentStatus::HistoryGapBlocked)
            );

            // Continuous complete_ledgers (e.g. Clio failover) -> ExpiredConfirmed + ResignSameTickets!
            let rpc_cont = ScriptedRpc(RefCell::new(
                |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(testnet_info(16_070, "16000-16070")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    other => Err(format!("unexpected 2c cont {other}")),
                },
            ));
            let client_cont = must(
                Testnet::with_transport(rpc_cont, "https://s.altnet", "https://faucet"),
                "client cont",
            );
            let exp_outcome = must(
                reconcile_on_startup(
                    &client_cont,
                    &store,
                    &ReconcileRequest {
                        steward_address: pre_snap.steward_address.clone(),
                        expected_network_id: TESTNET_NETWORK_ID,
                        previous_genesis_hash: None,
                        preset: TurnPacePreset::SeasonMode,
                        expected_post_sweep_balances: None,
                        auto_resubmit_in_flight: false,
                        season_closes_after_turn: false,
                    },
                ),
                "reconcile expired",
            );
            assert_eq!(
                exp_outcome,
                ReconcileOutcome::NeedsAction {
                    turn: 3,
                    step_idx: 0,
                    tx_kind: "Batch".to_owned(),
                    action: ReconcileAction::ResignSameTickets {
                        next_lls: 16_076,
                        outer_ticket: Some(505),
                        inner_tickets: vec![501, 502],
                        inner_hashes: vec![inner_h1, inner_h2],
                        observed_validated_ledger: 16_070,
                    },
                }
            );
            assert_eq!(
                must(store.load_tx_intent(3, 0), "load exp").map(|r| r.status),
                Some(TxIntentStatus::ExpiredConfirmed)
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Drill 3: Crash followed by Testnet wipe (`actNotFound` or ledger rewind) -> startup
    /// reconciler emits ZERO mutations (`submit` never called) and returns `NeedsPhoenixRehydration`.
    #[test]
    fn drill3_crash_followed_by_testnet_wipe_emits_zero_mutations_and_signals_phoenix() {
        let root = temp_dir("drill3_wipe");
        let db_path = root.join("drill3.sqlite3");
        {
            let store = must(StewardStore::open(&db_path), "open drill3 db");
            let mut clock = TableClockStateRow::new_turn(
                TableId(8803),
                5,
                TurnPacePreset::SeasonMode,
                22_000_000,
                815_100_000,
                "33".repeat(32),
            );
            clock.phase = TableClockPhase::Settling;
            clock.last_validated_ledger_index = 22_000_500;
            must(store.save_table_clock_state(&clock), "save clock");
        }

        let store = must(StewardStore::open(&db_path), "reopen drill3");

        // Case 3a: Steward account returns actNotFound -> AuthorityAccountMissing, zero submits!
        let submit_calls = Cell::new(0_u32);
        let submit_calls_a = &submit_calls;
        let rpc_missing = ScriptedRpc(RefCell::new(
            move |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info(22_000_600, "22000000-22000600")),
                "account_info" => {
                    Ok(json!({ "result": { "status": "error", "error": "actNotFound" } }))
                }
                "submit" => {
                    submit_calls_a.set(submit_calls_a.get() + 1);
                    Err("submit must NEVER be called on wipe".to_owned())
                }
                other => Err(format!("unexpected 3a {other}")),
            },
        ));
        let client_missing = must(
            Testnet::with_transport(rpc_missing, "https://s.altnet", "https://faucet"),
            "client 3a",
        );
        let out_missing = must(
            reconcile_on_startup(
                &client_missing,
                &store,
                &ReconcileRequest {
                    steward_address: "rStewardWiped00000000000000".to_owned(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::SeasonMode,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: true,
                    season_closes_after_turn: false,
                },
            ),
            "reconcile actNotFound",
        );
        assert_eq!(
            out_missing,
            ReconcileOutcome::NeedsPhoenixRehydration {
                wipe_signal: WipeSignal::AuthorityAccountMissing {
                    authority_address: "rStewardWiped00000000000000".to_owned(),
                },
            }
        );
        assert_eq!(submit_calls.get(), 0);

        // Case 3b: Ledger rewind (`validated_ledger.seq < last_validated_ledger_index`) -> LedgerRewind!
        let rpc_rewind = ScriptedRpc(RefCell::new(|_url: &str, method: &str, _params: &Value| {
            match method {
                "server_info" => Ok(testnet_info(150, "1-150")),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                other => Err(format!("unexpected 3b {other}")),
            }
        }));
        let client_rewind = must(
            Testnet::with_transport(rpc_rewind, "https://s.altnet", "https://faucet"),
            "client 3b",
        );
        let out_rewind = must(
            reconcile_on_startup(
                &client_rewind,
                &store,
                &ReconcileRequest {
                    steward_address: "rStewardWiped00000000000000".to_owned(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::SeasonMode,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: true,
                    season_closes_after_turn: false,
                },
            ),
            "reconcile rewind",
        );
        assert_eq!(
            out_rewind,
            ReconcileOutcome::NeedsPhoenixRehydration {
                wipe_signal: WipeSignal::LedgerRewind {
                    previous_ledger: 22_000_500,
                    observed_ledger: 150,
                },
            }
        );

        // Case 3c: Small rewind (within LEDGER_LAG_TOLERANCE, still < last_validated_ledger_index)
        //          and wrong network_id both fail safely!
        let rpc_small_rewind = ScriptedRpc(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info(22_000_490, "22000000-22000490")),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                other => Err(format!("unexpected 3c {other}")),
            },
        ));
        let client_small_rewind = must(
            Testnet::with_transport(rpc_small_rewind, "https://s.altnet", "https://faucet"),
            "client 3c",
        );
        let out_small_rewind = must(
            reconcile_on_startup(
                &client_small_rewind,
                &store,
                &ReconcileRequest {
                    steward_address: "rStewardWiped00000000000000".to_owned(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::SeasonMode,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: true,
                    season_closes_after_turn: false,
                },
            ),
            "reconcile small rewind",
        );
        assert!(matches!(
            out_small_rewind,
            ReconcileOutcome::NeedsPhoenixRehydration {
                wipe_signal: WipeSignal::LedgerRewind {
                    previous_ledger: 22_000_500,
                    observed_ledger: 22_000_490,
                }
            }
        ));

        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Drill 4: Post-sweep parity check passes (`0` divergence across multi-step standalone +
    /// `BatchV1_1`) -> pins all receipts/headers/balances, marks turn completed, runs
    /// `wal_checkpoint(TRUNCATE)`, opens Turn `t + 1`; AND refuses turn completion on `1`-milli-unit
    /// divergence!
    #[test]
    fn drill4_post_sweep_parity_gate_advances_and_truncates_wal_and_refuses_1_milli_divergence() {
        let root = temp_dir("drill4_parity");
        let db_path = root.join("drill4.sqlite3");

        let standalone_hash = "C1".repeat(32);
        let batch_outer = "D1".repeat(32);
        let batch_inner_1 = "E1".repeat(32);
        let batch_inner_2 = "E2".repeat(32);
        let expected_post = sample_balances(112_500, 87_500);

        {
            let store = must(StewardStore::open(&db_path), "open drill4");
            let mut clock = TableClockStateRow::new_turn(
                TableId(8804),
                6,
                TurnPacePreset::LiveClub,
                30_000,
                815_200_000,
                "44".repeat(32),
            );
            clock.phase = TableClockPhase::Settling;
            clock.last_validated_ledger_index = 30_010;
            must(store.save_table_clock_state(&clock), "save clock");

            // Step 0: Standalone OracleSet
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 6,
                    step_idx: 0,
                    tx_kind: "OracleSet".to_owned(),
                    tickets: TxIntentTickets {
                        outer_ticket: Some(900),
                        inner_tickets: Vec::new(),
                    },
                    precomputed_outer_hash: standalone_hash.clone(),
                    inner_hashes: Vec::new(),
                    candidate_outer_hashes: vec![standalone_hash.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "010203".to_owned(),
                    submitted_at_ledger_a: 30_010,
                    last_ledger_seq: 30_016,
                    fee_drops: 20,
                    status: TxIntentStatus::Submitted,
                }),
                "seed step 0",
            );
            // Step 1: BatchV1_1 (2 inner legs)
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 6,
                    step_idx: 1,
                    tx_kind: "Batch".to_owned(),
                    tickets: TxIntentTickets {
                        outer_ticket: Some(901),
                        inner_tickets: vec![902, 903],
                    },
                    precomputed_outer_hash: batch_outer.clone(),
                    inner_hashes: vec![batch_inner_1.clone(), batch_inner_2.clone()],
                    candidate_outer_hashes: vec![batch_outer.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "040506".to_owned(),
                    submitted_at_ledger_a: 30_011,
                    last_ledger_seq: 30_017,
                    fee_drops: 120,
                    status: TxIntentStatus::Submitted,
                }),
                "seed step 1",
            );
        }

        // First attempt: live balances diverge by 1 milli-unit (112_499 vs 112_500) -> REFUSED!
        // Steps 0 & 1 validate & pin cleanly, while Turn 6 MUST remain Settling (not Turn 7)!
        {
            let store = must(StewardStore::open(&db_path), "reopen drill4 div");
            let diverged_live = sample_balances(112_499, 87_500);
            let s_h = standalone_hash.clone();
            let b_o = batch_outer.clone();
            let b_i1 = batch_inner_1.clone();
            let b_i2 = batch_inner_2.clone();
            let rpc = ScriptedRpc(RefCell::new(
                move |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info(30_015, "30000-30015")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "ledger" => Ok(json!({
                        "result": {
                            "status": "success",
                            "ledger": {
                                "ledger_index": 30_015,
                                "ledger_hash": "55".repeat(32),
                                "close_time": 815_200_150
                            }
                        }
                    })),
                    "account_lines" => Ok(account_lines_reply_for_snapshot(
                        &diverged_live,
                        params["account"].as_str().unwrap_or_default(),
                    )),
                    "tx" => {
                        let h = params["transaction"].as_str().unwrap_or_default();
                        if h == s_h || h == b_o {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 30_014,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        } else if h == b_i1 || h == b_i2 {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 30_014,
                                    "meta": {
                                        "TransactionResult": "tesSUCCESS",
                                        "ParentBatchID": b_o
                                    }
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        }
                    }
                    other => Err(format!("unexpected 4a {other}")),
                },
            ));
            let client = must(
                Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
                "client 4a",
            );
            let res = reconcile_on_startup(
                &client,
                &store,
                &ReconcileRequest {
                    steward_address: expected_post.steward_address.clone(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::LiveClub,
                    expected_post_sweep_balances: Some(expected_post.clone()),
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: false,
                },
            );
            assert!(matches!(
                res,
                Err(StewardError::BalanceDivergence {
                    expected_milli: 112_500,
                    observed_milli: 112_499,
                    ..
                })
            ));
            let clock_still_t6 = must(store.load_table_clock_state(), "clock after div")
                .unwrap_or_else(|| panic!("missing clock"));
            assert_eq!(clock_still_t6.turn, 6);
            assert_eq!(clock_still_t6.phase, TableClockPhase::Settling);
            assert_eq!(
                must(store.load_tx_intent(6, 0), "s0").map(|r| r.status),
                Some(TxIntentStatus::ValidatedSuccess)
            );
            assert_eq!(
                must(store.load_tx_intent(6, 1), "s1").map(|r| r.status),
                Some(TxIntentStatus::ValidatedSuccess)
            );
        }

        // Second attempt (idempotent rerun with 0-divergence live balances) -> completes Turn 6,
        // pins AccountLinesSnapshot + LedgerHeader, opens Turn 7, and runs wal_checkpoint(TRUNCATE)!
        {
            let store = must(StewardStore::open(&db_path), "reopen drill4 ok");
            let post_ok = expected_post.clone();
            let rpc = ScriptedRpc(RefCell::new(
                move |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info(30_016, "30000-30016")),
                    "account_info" => Ok(
                        json!({ "result": { "status": "success", "account_data": { "Sequence": 10 } } }),
                    ),
                    "ledger" => Ok(json!({
                        "result": {
                            "status": "success",
                            "ledger": {
                                "ledger_index": 30_016,
                                "ledger_hash": "66".repeat(32),
                                "close_time": 815_200_160
                            }
                        }
                    })),
                    "account_lines" => Ok(account_lines_reply_for_snapshot(
                        &post_ok,
                        params["account"].as_str().unwrap_or_default(),
                    )),
                    other => Err(format!("unexpected 4b {other}")),
                },
            ));
            let client = must(
                Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
                "client 4b",
            );
            let outcome = must(
                reconcile_on_startup(
                    &client,
                    &store,
                    &ReconcileRequest {
                        steward_address: expected_post.steward_address.clone(),
                        expected_network_id: TESTNET_NETWORK_ID,
                        previous_genesis_hash: None,
                        preset: TurnPacePreset::LiveClub,
                        expected_post_sweep_balances: Some(expected_post.clone()),
                        auto_resubmit_in_flight: false,
                        season_closes_after_turn: false,
                    },
                ),
                "reconcile 4b ok",
            );
            assert!(matches!(
                outcome,
                ReconcileOutcome::TurnCompleted {
                    completed_turn: 6,
                    next_turn: Some(7),
                    settled_ledger_index: 30_016,
                    wal_checkpoint: WalCheckpointStats { busy: 0, .. },
                }
            ));

            let clock_t7 = must(store.load_table_clock_state(), "clock t7")
                .unwrap_or_else(|| panic!("missing clock t7"));
            assert_eq!(clock_t7.turn, 7);
            assert_eq!(clock_t7.phase, TableClockPhase::TalkAndMarket);
            assert_eq!(
                clock_t7.open_close_time_unix,
                815_200_160 + XRPL_RIPPLE_EPOCH_UNIX
            );
            assert_eq!(
                clock_t7.t_cancel_lock_unix,
                clock_t7.open_close_time_unix + 150
            );
            assert_eq!(
                clock_t7.t_commit_close_unix,
                clock_t7.open_close_time_unix + 600
            );
            assert_eq!(clock_t7.last_validated_ledger_hash, "66".repeat(32));

            // Verify all receipts + inner receipts + post-sweep snapshot are durably pinned!
            assert!(
                must(
                    store.load_pinned_ledger_record(
                        PinnedLedgerRecordKind::TxReceipt,
                        &standalone_hash
                    ),
                    "pin s0"
                )
                .is_some()
            );
            assert!(
                must(
                    store.load_pinned_ledger_record(
                        PinnedLedgerRecordKind::BatchInnerReceipt,
                        &batch_inner_1
                    ),
                    "pin b1"
                )
                .is_some()
            );
            assert!(
                must(
                    store.load_pinned_ledger_record(
                        PinnedLedgerRecordKind::AccountLinesSnapshot,
                        &post_sweep_snapshot_key(6)
                    ),
                    "pin post sweep"
                )
                .is_some()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconciler_covers_idle_rejected_standalone_season_close_and_standalone_client() {
        let store = must(StewardStore::open_in_memory(), "mem store");
        let snap = sample_balances(50_000, 50_000);

        // Idle table in TalkAndMarket with zero tx intents -> IdleReady.
        let clock = TableClockStateRow::new_turn(
            TableId(8805),
            1,
            TurnPacePreset::LiveClub,
            10,
            815_000_000,
            "77".repeat(32),
        );
        must(store.save_table_clock_state(&clock), "save idle clock");

        let rpc_standalone = ScriptedRpc(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": STANDALONE_NETWORK_ID,
                            "validation_quorum": 0,
                            "peers": 0,
                            "server_state": "full",
                            "complete_ledgers": "1-12",
                            "validated_ledger": { "seq": 12 }
                        }
                    }
                })),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                other => Err(format!("unexpected idle {other}")),
            },
        ));
        let sa_client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", rpc_standalone),
            "sa client",
        );
        let idle = must(
            reconcile_on_startup(
                &sa_client,
                &store,
                &ReconcileRequest {
                    steward_address: snap.steward_address.clone(),
                    expected_network_id: STANDALONE_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::LiveClub,
                    expected_post_sweep_balances: None,
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: false,
                },
            ),
            "idle reconcile",
        );
        assert_eq!(
            idle,
            ReconcileOutcome::IdleReady {
                turn: 1,
                phase: TableClockPhase::TalkAndMarket,
                observed_validated_ledger: 12,
            }
        );

        // Standalone step returning tecUNFUNDED -> pins receipt and returns StepRejectedPermanent!
        let rej_hash = "F9".repeat(32);
        must(
            store.upsert_tx_intent(&XrplTxIntentRow {
                turn: 1,
                step_idx: 0,
                tx_kind: "Clawback".to_owned(),
                tickets: TxIntentTickets {
                    outer_ticket: Some(50),
                    inner_tickets: Vec::new(),
                },
                precomputed_outer_hash: rej_hash.clone(),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec![rej_hash.clone()],
                reverted_outer_hashes: Vec::new(),
                signed_blob: "CAFE".to_owned(),
                submitted_at_ledger_a: 12,
                last_ledger_seq: 18,
                fee_drops: 15,
                status: TxIntentStatus::Submitted,
            }),
            "seed clawback",
        );
        let rpc_rej = ScriptedRpc(RefCell::new(|_url: &str, method: &str, _params: &Value| {
            match method {
                "server_info" => Ok(testnet_info(15, "1-15")),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                "ledger" => Ok(
                    json!({ "result": { "status": "success", "ledger": { "ledger_index": 14, "close_time": 815_000_020 } } }),
                ),
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 14,
                        "meta": { "TransactionResult": "tecUNFUNDED_PAYMENT" }
                    }
                })),
                other => Err(format!("unexpected rej {other}")),
            }
        }));
        let tn_rej = must(
            Testnet::with_transport(rpc_rej, "https://s.altnet", "https://faucet"),
            "tn rej",
        );
        let rej_out = must(
            reconcile_on_startup(
                &tn_rej,
                &store,
                &ReconcileRequest {
                    steward_address: snap.steward_address.clone(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::LiveClub,
                    expected_post_sweep_balances: Some(snap.clone()),
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: true,
                },
            ),
            "reconcile tec",
        );
        assert_eq!(
            rej_out,
            ReconcileOutcome::StepRejectedPermanent {
                turn: 1,
                step_idx: 0,
                tx_kind: "Clawback".to_owned(),
                outer_hash: rej_hash.clone(),
                engine_result: "tecUNFUNDED_PAYMENT".to_owned(),
            }
        );
        assert!(
            must(
                store.load_pinned_ledger_record(PinnedLedgerRecordKind::TxReceipt, &rej_hash),
                "pinned rejected receipt"
            )
            .is_some()
        );

        // Season closing completion transitions table_clock_state.phase -> Completed!
        let mut ok_intent = must(store.load_tx_intent(1, 0), "load intent")
            .unwrap_or_else(|| panic!("missing intent"));
        ok_intent.status = TxIntentStatus::ValidatedSuccess;
        must(store.upsert_tx_intent(&ok_intent), "mark validated");
        let snap_close = snap.clone();
        let rpc_close = ScriptedRpc(RefCell::new(
            move |_url: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(testnet_info(20, "1-20")),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                "ledger" => Ok(json!({
                    "result": {
                        "status": "success",
                        "ledger": {
                            "ledger_index": 20,
                            "ledger_hash": "88".repeat(32),
                            "close_time": 815_000_200
                        }
                    }
                })),
                "account_lines" => Ok(account_lines_reply_for_snapshot(
                    &snap_close,
                    params["account"].as_str().unwrap_or_default(),
                )),
                other => Err(format!("unexpected close {other}")),
            },
        ));
        let tn_close = must(
            Testnet::with_transport(rpc_close, "https://s.altnet", "https://faucet"),
            "tn close",
        );
        let closed = must(
            reconcile_on_startup(
                &tn_close,
                &store,
                &ReconcileRequest {
                    steward_address: snap.steward_address.clone(),
                    expected_network_id: TESTNET_NETWORK_ID,
                    previous_genesis_hash: None,
                    preset: TurnPacePreset::LiveClub,
                    expected_post_sweep_balances: Some(snap),
                    auto_resubmit_in_flight: false,
                    season_closes_after_turn: true,
                },
            ),
            "reconcile season close",
        );
        assert!(matches!(
            closed,
            ReconcileOutcome::TurnCompleted {
                completed_turn: 1,
                next_turn: None,
                settled_ledger_index: 20,
                ..
            }
        ));
        assert_eq!(
            must(store.load_table_clock_state(), "closed clock").map(|c| c.phase),
            Some(TableClockPhase::Completed)
        );
    }

    #[test]
    fn reconciler_enforces_network_genesis_batch_error_and_parity_edge_guards() {
        let store = must(StewardStore::open_in_memory(), "mem store");
        let snap = sample_balances(10_000, 20_000);

        // 1. Missing table_clock_state fails closed.
        let noop_rpc = ScriptedRpc(RefCell::new(|_u: &str, m: &str, _p: &Value| match m {
            "server_info" => Ok(testnet_info(100, "1-100")),
            other => Err(format!("unexpected {other}")),
        }));
        let tn_noop = must(
            Testnet::with_transport(noop_rpc, "https://s.altnet", "https://faucet"),
            "tn noop",
        );
        let base_req = ReconcileRequest {
            steward_address: snap.steward_address.clone(),
            expected_network_id: TESTNET_NETWORK_ID,
            previous_genesis_hash: None,
            preset: TurnPacePreset::LiveClub,
            expected_post_sweep_balances: Some(snap.clone()),
            auto_resubmit_in_flight: false,
            season_closes_after_turn: false,
        };
        assert!(matches!(
            reconcile_on_startup(&tn_noop, &store, &base_req),
            Err(StewardError::Storage(_))
        ));

        // Seed clock state, then test client network_id mismatch & server_info network_id mismatch.
        let mut clock = TableClockStateRow::new_turn(
            TableId(8806),
            2,
            TurnPacePreset::LiveClub,
            100,
            815_000_000,
            "11".repeat(32),
        );
        clock.phase = TableClockPhase::Settling;
        must(store.save_table_clock_state(&clock), "save clock");
        assert!(matches!(
            reconcile_on_startup(
                &tn_noop,
                &store,
                &ReconcileRequest {
                    expected_network_id: STANDALONE_NETWORK_ID,
                    ..base_req.clone()
                }
            ),
            Err(StewardError::Protocol(_))
        ));

        // 2. Genesis hash change + server_info fallback to ledger(validated) when validated_ledger omitted!
        let rpc_gen = ScriptedRpc(RefCell::new(
            |_u: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": { "network_id": TESTNET_NETWORK_ID, "complete_ledgers": "1-120" }
                    }
                })),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                "ledger" => {
                    if params.get("ledger_index") == Some(&json!(1)) {
                        Ok(
                            json!({ "result": { "status": "success", "ledger": { "ledger_index": 1, "ledger_hash": "NEW_GENESIS" } } }),
                        )
                    } else {
                        Ok(
                            json!({ "result": { "status": "success", "ledger": { "ledger_index": 120, "close_time": 815_000_100, "ledger_hash": "22".repeat(32) } } }),
                        )
                    }
                }
                other => Err(format!("unexpected gen {other}")),
            },
        ));
        let tn_gen = must(
            Testnet::with_transport(rpc_gen, "https://s.altnet", "https://faucet"),
            "tn gen",
        );
        let gen_out = must(
            reconcile_on_startup(
                &tn_gen,
                &store,
                &ReconcileRequest {
                    previous_genesis_hash: Some("OLD_GENESIS".to_owned()),
                    ..base_req.clone()
                },
            ),
            "reconcile genesis change",
        );
        assert!(matches!(
            gen_out,
            ReconcileOutcome::NeedsPhoenixRehydration {
                wipe_signal: WipeSignal::GenesisHashChanged { .. }
            }
        ));

        // 3. Already RejectedPermanent intent returns StepRejectedPermanent immediately;
        //    Batch outer tec* failure marks RejectedPermanent; partial inner / wrong ParentBatchID
        //    returns BatchInnerFailed; missing PreStepAccountLines returns ArchivistIntegrity;
        //    boundary-race validation after L_val > LLS validates instead of expiring!
        let h_out = "AB".repeat(32);
        let h_in1 = "CD".repeat(32);
        let h_in2 = "EF".repeat(32);
        let batch_intent = XrplTxIntentRow {
            turn: 2,
            step_idx: 0,
            tx_kind: "Batch".to_owned(),
            tickets: TxIntentTickets {
                outer_ticket: Some(20),
                inner_tickets: vec![21, 22],
            },
            precomputed_outer_hash: h_out.clone(),
            inner_hashes: vec![h_in1.clone(), h_in2.clone()],
            candidate_outer_hashes: Vec::new(), // exercises effective_candidate_hashes fallback
            reverted_outer_hashes: Vec::new(),
            signed_blob: "BEEF".to_owned(),
            submitted_at_ledger_a: 100,
            last_ledger_seq: 106,
            fee_drops: 100,
            status: TxIntentStatus::RejectedPermanent,
        };
        must(store.upsert_tx_intent(&batch_intent), "seed rejected");
        let rpc_min = ScriptedRpc(RefCell::new(|_u: &str, m: &str, _p: &Value| match m {
            "server_info" => Ok(testnet_info(110, "1-110")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            other => Err(format!("unexpected min {other}")),
        }));
        let tn_min = must(
            Testnet::with_transport(rpc_min, "https://s.altnet", "https://faucet"),
            "tn min",
        );
        assert!(matches!(
            must(
                reconcile_on_startup(&tn_min, &store, &base_req),
                "already rej"
            ),
            ReconcileOutcome::StepRejectedPermanent { .. }
        ));

        // Batch outer tec* failure
        let mut active_batch = batch_intent.clone();
        active_batch.status = TxIntentStatus::Submitted;
        must(store.upsert_tx_intent(&active_batch), "seed active batch");
        let rpc_btec = ScriptedRpc(RefCell::new(|_u: &str, m: &str, _p: &Value| match m {
            "server_info" => Ok(testnet_info(104, "1-104")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            "ledger" => Ok(json!({ "result": { "status": "error", "error": "lgrNotFound" } })),
            "tx" => Ok(
                json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tecINSUFFICIENT_RESERVE" } } }),
            ),
            other => Err(format!("unexpected btec {other}")),
        }));
        let tn_btec = must(
            Testnet::with_transport(rpc_btec, "https://s.altnet", "https://faucet"),
            "tn btec",
        );
        assert!(matches!(
            must(reconcile_on_startup(&tn_btec, &store, &base_req), "batch tec"),
            ReconcileOutcome::StepRejectedPermanent {
                ref engine_result,
                ..
            } if engine_result == "tecINSUFFICIENT_RESERVE"
        ));

        // Partial tfAllOrNothing inner state (inner 1 ok, inner 2 txnNotFound) -> BatchInnerFailed!
        must(store.upsert_tx_intent(&active_batch), "reset batch");
        let h_out_p = h_out.clone();
        let h_in1_p = h_in1.clone();
        let rpc_partial = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| match m {
            "server_info" => Ok(testnet_info(104, "1-104")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            "ledger" => Ok(
                json!({ "result": { "status": "success", "ledger": { "ledger_index": 103, "close_time": 815_000_050 } } }),
            ),
            "tx" => {
                let h = p["transaction"].as_str().unwrap_or_default();
                if h == h_out_p {
                    Ok(
                        json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tesSUCCESS" } } }),
                    )
                } else if h == h_in1_p {
                    Ok(
                        json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tesSUCCESS", "ParentBatchID": h_out_p } } }),
                    )
                } else {
                    Ok(json!({ "result": { "error": "txnNotFound" } }))
                }
            }
            other => Err(format!("unexpected partial {other}")),
        }));
        let tn_partial = must(
            Testnet::with_transport(rpc_partial, "https://s.altnet", "https://faucet"),
            "tn partial",
        );
        assert!(matches!(
            reconcile_on_startup(&tn_partial, &store, &base_req),
            Err(StewardError::BatchInnerFailed { .. })
        ));

        // Wrong ParentBatchID on inner -> BatchInnerFailed!
        let h_out_w = h_out.clone();
        let rpc_wrong_parent = ScriptedRpc(RefCell::new(
            move |_u: &str, m: &str, p: &Value| match m {
                "server_info" => Ok(testnet_info(104, "1-104")),
                "account_info" => Ok(
                    json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }),
                ),
                "ledger" => Ok(
                    json!({ "result": { "status": "success", "ledger": { "ledger_index": 103, "close_time": 815_000_050 } } }),
                ),
                "tx" => {
                    let h = p["transaction"].as_str().unwrap_or_default();
                    if h == h_out_w {
                        Ok(
                            json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tesSUCCESS" } } }),
                        )
                    } else {
                        Ok(
                            json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tesSUCCESS", "ParentBatchID": "00".repeat(32) } } }),
                        )
                    }
                }
                other => Err(format!("unexpected wp {other}")),
            },
        ));
        let tn_wp = must(
            Testnet::with_transport(rpc_wrong_parent, "https://s.altnet", "https://faucet"),
            "tn wp",
        );
        assert!(matches!(
            reconcile_on_startup(&tn_wp, &store, &base_req),
            Err(StewardError::BatchInnerFailed { .. })
        ));

        // Missing PreStepAccountLines pin when outer tesSUCCESS & all inners txnNotFound -> ArchivistIntegrity!
        let h_out_m = h_out.clone();
        let rpc_no_pre = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| match m {
            "server_info" => Ok(testnet_info(104, "1-104")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            "ledger" => Ok(
                json!({ "result": { "status": "success", "ledger": { "ledger_index": 103, "close_time": 815_000_050 } } }),
            ),
            "tx" => {
                if p["transaction"].as_str() == Some(h_out_m.as_str()) {
                    Ok(
                        json!({ "result": { "validated": true, "ledger_index": 103, "meta": { "TransactionResult": "tesSUCCESS" } } }),
                    )
                } else {
                    Ok(json!({ "result": { "error": "txnNotFound" } }))
                }
            }
            other => Err(format!("unexpected no pre {other}")),
        }));
        let tn_no_pre = must(
            Testnet::with_transport(rpc_no_pre, "https://s.altnet", "https://faucet"),
            "tn no pre",
        );
        assert!(matches!(
            reconcile_on_startup(&tn_no_pre, &store, &base_req),
            Err(StewardError::ArchivistIntegrity(_))
        ));

        // Boundary-race validation after L_val > LLS (1st tx poll txnNotFound, 2nd poll validated)
        // + missing expected_post_sweep_balances error!
        let mut standalone_race = active_batch;
        standalone_race.tx_kind = "OracleSet".to_owned();
        standalone_race.inner_hashes.clear();
        standalone_race.reverted_outer_hashes.clear();
        must(store.upsert_tx_intent(&standalone_race), "seed race");
        let tx_calls = Cell::new(0_u32);
        let rpc_race = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, _p: &Value| match m {
            "server_info" => Ok(testnet_info(110, "1-110")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            "ledger" => Ok(
                json!({ "result": { "status": "success", "ledger": { "ledger_index": 106, "close_time": 815_000_060 } } }),
            ),
            "tx" => {
                let n = tx_calls.get() + 1;
                tx_calls.set(n);
                if n == 1 {
                    Ok(json!({ "result": { "error": "txnNotFound" } }))
                } else {
                    Ok(
                        json!({ "result": { "validated": true, "ledger_index": 106, "meta": { "TransactionResult": "tesSUCCESS" } } }),
                    )
                }
            }
            other => Err(format!("unexpected race {other}")),
        }));
        let tn_race = must(
            Testnet::with_transport(rpc_race, "https://s.altnet", "https://faucet"),
            "tn race",
        );
        assert!(matches!(
            reconcile_on_startup(
                &tn_race,
                &store,
                &ReconcileRequest {
                    expected_post_sweep_balances: None,
                    ..base_req.clone()
                }
            ),
            Err(StewardError::Protocol(_))
        ));

        // 4. verify_account_lines_parity_rpc edge cases: paginated marker, extra seat currency,
        //    Steward issuer divergence, and extra Steward currency!
        let rpc_paged_extra = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| {
            if m == "server_info" {
                return Ok(testnet_info(120, "1-120"));
            }
            if m != "account_lines" {
                return Err(format!("unexpected {m}"));
            }
            let acct = p["account"].as_str().unwrap_or_default();
            if acct == "rSeatZero000000000000000000" {
                if p.get("marker").is_none() {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "marker": "page2",
                            "lines": [{ "account": "rStewardIssuer0000000000000", "currency": "CRED", "balance": "10.000" }]
                        }
                    }))
                } else {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "lines": [{ "account": "rStewardIssuer0000000000000", "currency": "R00", "balance": "0.001" }]
                        }
                    }))
                }
            } else {
                Ok(json!({ "result": { "status": "success", "lines": [] } }))
            }
        }));
        let tn_extra_seat = must(
            Testnet::with_transport(rpc_paged_extra, "https://s.altnet", "https://faucet"),
            "tn extra seat",
        );
        assert!(matches!(
            verify_account_lines_parity_rpc(&tn_extra_seat, &snap),
            Err(StewardError::BalanceDivergence {
                ref target,
                ref currency,
                expected_milli: 0,
                observed_milli: 1,
            }) if target == "seat 0" && currency == "R00"
        ));

        let snap_steward_div = snap.clone();
        let rpc_steward_div = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| {
            if m == "server_info" {
                return Ok(testnet_info(120, "1-120"));
            }
            if m != "account_lines" {
                return Err(format!("unexpected {m}"));
            }
            let acct = p["account"].as_str().unwrap_or_default();
            if acct == snap_steward_div.steward_address {
                Ok(json!({
                    "result": {
                        "status": "success",
                        "lines": [{ "account": "rSeatZero000000000000000000", "currency": "CRED", "balance": "-29.999" }]
                    }
                }))
            } else {
                Ok(account_lines_reply_for_snapshot(&snap_steward_div, acct))
            }
        }));
        let tn_st_div = must(
            Testnet::with_transport(rpc_steward_div, "https://s.altnet", "https://faucet"),
            "tn st div",
        );
        assert!(matches!(
            verify_account_lines_parity_rpc(&tn_st_div, &snap),
            Err(StewardError::BalanceDivergence {
                ref target,
                expected_milli: -30_000,
                observed_milli: -29_999,
                ..
            }) if target == "steward"
        ));

        let snap_steward_extra = snap.clone();
        let rpc_steward_extra = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| {
            if m == "server_info" {
                return Ok(testnet_info(120, "1-120"));
            }
            if m != "account_lines" {
                return Err(format!("unexpected {m}"));
            }
            let acct = p["account"].as_str().unwrap_or_default();
            if acct == snap_steward_extra.steward_address {
                Ok(json!({
                    "result": {
                        "status": "success",
                        "lines": [
                            { "account": "rSeatZero000000000000000000", "currency": "CRED", "balance": "-30.000" },
                            { "account": "rSeatZero000000000000000000", "currency": "R00", "balance": "-1.000" }
                        ]
                    }
                }))
            } else {
                Ok(account_lines_reply_for_snapshot(&snap_steward_extra, acct))
            }
        }));
        let tn_st_ex = must(
            Testnet::with_transport(rpc_steward_extra, "https://s.altnet", "https://faucet"),
            "tn st ex",
        );
        assert!(matches!(
            verify_account_lines_parity_rpc(&tn_st_ex, &snap),
            Err(StewardError::BalanceDivergence {
                ref target,
                ref currency,
                expected_milli: 0,
                observed_milli: -1_000,
            }) if target == "steward" && currency == "R00"
        ));
    }

    #[test]
    fn reconcile_on_startup_resumes_all_settling_substates_without_spurious_step5_failure() {
        let store = must(StewardStore::open_in_memory(), "in-memory store");
        let mut clock = TableClockStateRow::new_turn(
            TableId(9801),
            1,
            TurnPacePreset::LiveClub,
            100,
            815_000_000,
            "AA".repeat(32),
        );
        clock.phase = TableClockPhase::Settling;
        must(store.save_table_clock_state(&clock), "save settling clock");

        let snap = sample_balances(30_000, 0);
        let rpc_ok = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| match m {
            "server_info" => Ok(testnet_info(105, "1-105")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            other => Err(format!("unexpected settling rpc {other} params={p}")),
        }));
        let tn_ok = must(
            Testnet::with_transport(rpc_ok, "https://s.altnet", "https://faucet"),
            "tn ok",
        );
        let req = ReconcileRequest {
            steward_address: snap.steward_address.clone(),
            expected_network_id: TESTNET_NETWORK_ID,
            previous_genesis_hash: None,
            preset: TurnPacePreset::LiveClub,
            expected_post_sweep_balances: None,
            auto_resubmit_in_flight: false,
            season_closes_after_turn: false,
        };

        // 1. Pre-commit: clock is `Settling` with empty intents -> IdleReady(Settling).
        let out_pre = must(reconcile_on_startup(&tn_ok, &store, &req), "pre-commit");
        assert!(matches!(
            out_pre,
            ReconcileOutcome::IdleReady {
                turn: 1,
                phase: TableClockPhase::Settling,
                observed_validated_ledger: 105,
            }
        ));

        // 2. Post-commit, post-reveal, and post-delegate -> all IdleReady(Settling).
        for (step_idx, tx_kind, hash) in [
            (0_u32, "CommitWave", "11".repeat(32)),
            (1_u32, "RevealWave", "22".repeat(32)),
            (12_u32, "Delegate", "33".repeat(32)),
        ] {
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 1,
                    step_idx,
                    tx_kind: tx_kind.to_owned(),
                    tickets: TxIntentTickets::default(),
                    precomputed_outer_hash: hash.clone(),
                    inner_hashes: Vec::new(),
                    candidate_outer_hashes: vec![hash],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: String::new(),
                    submitted_at_ledger_a: 100,
                    last_ledger_seq: 106,
                    fee_drops: 0,
                    status: TxIntentStatus::ValidatedSuccess,
                }),
                "seed pre-sweep intent",
            );
            let out = must(reconcile_on_startup(&tn_ok, &store, &req), tx_kind);
            assert!(matches!(
                out,
                ReconcileOutcome::IdleReady {
                    turn: 1,
                    phase: TableClockPhase::Settling,
                    ..
                }
            ));
        }

        // 3. Post-sweep: when Sweep already executed + expected balances supplied -> TurnCompleted!
        must(
            store.upsert_tx_intent(&XrplTxIntentRow {
                turn: 1,
                step_idx: 100,
                tx_kind: "Sweep".to_owned(),
                tickets: TxIntentTickets::default(),
                precomputed_outer_hash: "44".repeat(32),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec!["44".repeat(32)],
                reverted_outer_hashes: Vec::new(),
                signed_blob: String::new(),
                submitted_at_ledger_a: 100,
                last_ledger_seq: 106,
                fee_drops: 0,
                status: TxIntentStatus::ValidatedSuccess,
            }),
            "seed sweep intent",
        );
        // Without expected_post_sweep_balances, Sweep ValidatedSuccess STILL fails closed at Step 5.
        assert!(matches!(
            reconcile_on_startup(&tn_ok, &store, &req),
            Err(StewardError::Protocol(_))
        ));

        let snap_post = snap.clone();
        let rpc_post = ScriptedRpc(RefCell::new(move |_u: &str, m: &str, p: &Value| match m {
            "server_info" => Ok(testnet_info(125, "1-125")),
            "account_info" => {
                Ok(json!({ "result": { "status": "success", "account_data": { "Sequence": 1 } } }))
            }
            "account_lines" => {
                let acct = p["account"].as_str().unwrap_or_default();
                if acct == snap_post.steward_address {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "lines": [{ "account": "rSeatZero000000000000000000", "currency": "CRED", "balance": "-30.000" }]
                        }
                    }))
                } else {
                    Ok(account_lines_reply_for_snapshot(&snap_post, acct))
                }
            }
            "ledger" => Ok(json!({
                "result": {
                    "status": "success",
                    "ledger": { "ledger_index": 125, "close_time": 815_000_100, "ledger_hash": "BB".repeat(32) }
                }
            })),
            other => Err(format!("unexpected post-sweep rpc {other}")),
        }));
        let tn_post = must(
            Testnet::with_transport(rpc_post, "https://s.altnet", "https://faucet"),
            "tn post",
        );
        let out_post = must(
            reconcile_on_startup(
                &tn_post,
                &store,
                &ReconcileRequest {
                    expected_post_sweep_balances: Some(snap),
                    ..req
                },
            ),
            "post-sweep TurnCompleted",
        );
        assert!(matches!(
            out_post,
            ReconcileOutcome::TurnCompleted {
                completed_turn: 1,
                next_turn: Some(2),
                settled_ledger_index: 125,
                ..
            }
        ));
    }

    #[test]
    fn reconcile_validated_hit_rejects_batch_intent_with_empty_inner_hashes() {
        let root = temp_dir("batch_empty_inners");
        let db_path = root.join("batch_empty.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");
        let outer_hash = "E1".repeat(32);
        let mut intent = XrplTxIntentRow {
            turn: 1,
            step_idx: 0,
            tx_kind: "Batch".to_owned(),
            tickets: TxIntentTickets::default(),
            precomputed_outer_hash: outer_hash.clone(),
            inner_hashes: Vec::new(),
            candidate_outer_hashes: vec![outer_hash.clone()],
            reverted_outer_hashes: Vec::new(),
            signed_blob: "00".to_owned(),
            submitted_at_ledger_a: 100,
            last_ledger_seq: 120,
            fee_drops: 120,
            status: TxIntentStatus::Submitted,
        };
        must(store.upsert_tx_intent(&intent), "upsert empty batch intent");

        let rpc = ScriptedRpc(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info(110, "100-110")),
                "ledger" => Ok(json!({
                    "result": {
                        "status": "success",
                        "ledger": { "ledger_index": 105, "close_time": 815_000_000, "ledger_hash": "AA".repeat(32) }
                    }
                })),
                other => Err(format!("unexpected rpc {other}")),
            },
        ));
        let client = must(
            Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
            "testnet client",
        );
        let hit = ValidatedCandidateHit {
            outer_hash,
            ledger_index: 105,
            engine_result: "tesSUCCESS".to_owned(),
            raw_tx_reply: json!({
                "validated": true,
                "ledger_index": 105,
                "meta": { "TransactionResult": "tesSUCCESS" }
            }),
        };
        let err = match reconcile_validated_hit(&client, &store, &mut intent, hit) {
            Err(e) => e,
            Ok(_) => panic!("Batch intent with empty inner_hashes must be rejected"),
        };
        assert!(matches!(err, StewardError::Storage(_)), "{err}");
        assert_eq!(intent.status, TxIntentStatus::Submitted);
        let _ = std::fs::remove_dir_all(&root);
    }
}
