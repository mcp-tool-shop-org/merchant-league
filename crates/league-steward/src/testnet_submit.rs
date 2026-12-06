//! Reliable XRPL Testnet & stand-alone transaction submission, `LLS = A + 6` expiry
//! confirmation, `complete_ledgers` history-gap guard, multi-RPC failover, and `BatchV1_1`
//! ticket-preserving retry state machine (Phase 4a Card 4a.1).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use league_ledger::TESTNET_NETWORK_ID;
use league_ledger::client::{LedgerError, Testnet, Transport, complete_ledgers_covers};
use league_standalone::STANDALONE_NETWORK_ID;
use league_standalone::client::{StandAlone, StandAloneAccount, StandAloneError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::codec::{
    BatchEnvelopeParams, FeeSnapshot, SeqOrTicket, TicketPool, VerifiedBatchInner,
    VerifiedBatchResult, batch_base_fee_drops, compute_scaled_fee_drops,
    prepare_batch_all_or_nothing_for_network, prepare_raw_json_tx_for_network,
    regent_delegated_fee_drops, validate_regent_delegated_tx,
};
use crate::error::StewardError;

/// Default `LastLedgerSequence` offset above the current validated ledger `A` on public
/// Testnet (`LLS = A + 6`, ~20–24s bounded finality window).
pub const TESTNET_LAST_LEDGER_OFFSET: u32 = 6;

/// Unified XRPL JSON-RPC surface implemented for both public [`Testnet`] (`network_id == 1`)
/// and local [`StandAlone`] (`network_id == 21337`), letting Phase 4a submission and cleanup
/// pipelines run identically across both networks without breaking Phase 1–3 tests.
pub trait XrplRpcClient {
    /// Network identifier (`1` for public Testnet, `21337` for stand-alone).
    fn network_id(&self) -> u32;

    /// `true` for local stand-alone `xrpld` (advances via `ledger_accept`), `false` for public Testnet.
    fn is_standalone(&self) -> bool;

    /// Call an XRPL JSON-RPC method and return its `result` object.
    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, StewardError>;

    /// Look up transaction `tx_hash`, failing over across archival endpoints on public Testnet.
    fn lookup_tx(&self, tx_hash: &str) -> Result<Value, StewardError>;

    /// Advance the ledger once in stand-alone mode; no-op on consensus Testnet.
    fn advance_ledger_if_standalone(&self) -> Result<(), StewardError>;

    /// Verify required amendments on boot (`verify_required_amendments` on public Testnet —
    /// 8 active amendments, tolerating retired core `Checks`/`TicketBatch`/`Clawback` as
    /// `enabled: false`; `verify_v2_amendments` on stand-alone).
    fn verify_boot_amendments(&self) -> Result<Vec<String>, StewardError>;
}

impl<T: Transport> XrplRpcClient for Testnet<T> {
    fn network_id(&self) -> u32 {
        TESTNET_NETWORK_ID
    }

    fn is_standalone(&self) -> bool {
        false
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, StewardError> {
        self.call(method, params).map_err(StewardError::Ledger)
    }

    fn lookup_tx(&self, tx_hash: &str) -> Result<Value, StewardError> {
        self.lookup_tx_across_endpoints(tx_hash)
            .map_err(StewardError::Ledger)
    }

    fn advance_ledger_if_standalone(&self) -> Result<(), StewardError> {
        Ok(())
    }

    fn verify_boot_amendments(&self) -> Result<Vec<String>, StewardError> {
        let report = self.verify_required_amendments()?;
        Ok(report.verified_enabled)
    }
}

impl<T: Transport> XrplRpcClient for StandAlone<T> {
    fn network_id(&self) -> u32 {
        STANDALONE_NETWORK_ID
    }

    fn is_standalone(&self) -> bool {
        true
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, StewardError> {
        self.call(method, params).map_err(StewardError::StandAlone)
    }

    fn lookup_tx(&self, tx_hash: &str) -> Result<Value, StewardError> {
        self.call("tx", json!({ "transaction": tx_hash }))
            .map_err(StewardError::StandAlone)
    }

    fn advance_ledger_if_standalone(&self) -> Result<(), StewardError> {
        let _ = self.ledger_accept()?;
        Ok(())
    }

    fn verify_boot_amendments(&self) -> Result<Vec<String>, StewardError> {
        let report = self.verify_v2_amendments()?;
        Ok(report.verified_enabled)
    }
}

/// Tuning parameters for [`TestnetSubmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitPolicy {
    /// Offset added to validated ledger `A` for `LastLedgerSequence` (`default = 6`).
    pub lls_offset: u32,
    /// Delay between validation polls (`Duration::ZERO` in scripted tests).
    pub poll_interval: Duration,
    /// Maximum `tx` poll iterations per attempt before aborting if ledger never advances.
    pub max_polls_per_attempt: u32,
    /// Maximum submission attempts per logical operation (`default = 4`).
    pub max_attempts: u32,
    /// Initial fee safety numerator (`default = 6`, i.e. `1.2x` level-scaled base).
    pub fee_safety_num: u64,
    /// Initial fee safety denominator (`default = 5`).
    pub fee_safety_den: u64,
    /// Retry fee escalation numerator (`default = 3`, i.e. `1.5x` per retry, capped at `CapDrops`).
    pub retry_fee_bump_num: u64,
    /// Retry fee escalation denominator (`default = 2`).
    pub retry_fee_bump_den: u64,
}

impl Default for SubmitPolicy {
    fn default() -> Self {
        Self {
            lls_offset: TESTNET_LAST_LEDGER_OFFSET,
            poll_interval: Duration::from_secs(1),
            max_polls_per_attempt: 30,
            max_attempts: 4,
            fee_safety_num: 6,
            fee_safety_den: 5,
            retry_fee_bump_num: 3,
            retry_fee_bump_den: 2,
        }
    }
}

/// Why a submission attempt scheduled a bounded retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetryReason {
    /// Fee was too low (`telINSUF_FEE_P`, `telCAN_NOT_QUEUE*`) or tx expired past `LLS`.
    FeeEscalation {
        /// Preliminary or expiry code triggering escalation.
        code: String,
    },
    /// Outer `BatchV1_1` validated `tesSUCCESS` while an inner leg reverted, consuming the
    /// outer ticket while leaving inner tickets unconsumed.
    BatchInnerReverted {
        /// Outer `Batch` hash that validated without committing its inner legs.
        outer_hash: String,
    },
    /// Account sequence or ticket was not yet visible (`terPRE_SEQ` / `terPRE_TICKET`) or
    /// required ledger refresh (`tefPAST_SEQ` / `tefNO_TICKET`).
    SequenceOrTicketRefresh {
        /// Preliminary engine result code.
        code: String,
    },
}

/// Current lifecycle state recorded in [`TxSubmissionRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubmissionState {
    /// Accepted provisionally (`tes*` or `terQUEUED`) and awaiting consensus validation.
    Pending {
        /// Preliminary `submit` `engine_result`.
        preliminary: String,
    },
    /// Validated in a consensus ledger (`validated == true`).
    Validated {
        /// Validated transaction hash.
        tx_hash: String,
        /// Validated ledger sequence holding `tx_hash`.
        ledger_index: u64,
        /// Validated `meta.TransactionResult`.
        engine_result: String,
    },
    /// Confirmed absent across every ledger in `[submitted_at_ledger_a..=last_ledger_seq]`
    /// with continuous `complete_ledgers` coverage.
    ExpiredConfirmed {
        /// Validated ledger sequence strictly greater than `last_ledger_seq`.
        observed_validated_ledger: u64,
    },
    /// Permanently rejected (`tem*`, non-retryable `tef*`, or validated `tec*`).
    RejectedPermanent {
        /// XRPL engine or metadata result code.
        engine_result: String,
    },
    /// Scheduled for retry with updated fee/LLS (or fresh outer ticket on inner revert).
    NeedsRetry {
        /// Structured reason for retry.
        reason: RetryReason,
    },
    /// Blocked from declaring expiry because the node's `complete_ledgers` has a gap.
    HistoryGapBlocked {
        /// First ledger `A`.
        start_ledger: u64,
        /// Expiry bound `LLS`.
        end_ledger: u64,
        /// Raw `complete_ledgers` range string observed.
        complete_ledgers: String,
    },
}

/// Durable submission ledger record tracking candidate hashes, ticket assignments, and
/// `LLS` bounds across retries and crash recovery (Phase 4a Cards 4a.1 & 4a.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxSubmissionRecord {
    /// Transaction type label (e.g. `"Batch"`, `"EscrowFinish"`, `"Payment(Delegate)"`).
    pub tx_kind: String,
    /// Submitting account classic address.
    pub account: String,
    /// Every locally signed outer tx hash submitted across all attempts (checked before retry).
    pub candidate_outer_hashes: Vec<String>,
    /// Outer `BatchV1_1` hashes confirmed validated with reverted inner legs (excluded from
    /// future candidate polling so retries never re-match a dead outer hash).
    pub reverted_outer_hashes: Vec<String>,
    /// Pre-computed inner transaction hashes (non-empty for `BatchV1_1` envelopes).
    pub inner_hashes: Vec<String>,
    /// Outer `TicketSequence` currently bound to this operation, if ticketed.
    pub outer_ticket_used: Option<u32>,
    /// Inner `TicketSequence` assignments in `RawTransactions` order, if ticketed.
    pub inner_tickets_used: Vec<u32>,
    /// Validated ledger `A` observed immediately prior to the latest submission attempt.
    pub submitted_at_ledger_a: u64,
    /// `LastLedgerSequence` (`A + lls_offset`) on the latest submission attempt.
    pub last_ledger_seq: u32,
    /// Fee in drops used on the latest submission attempt.
    pub fee_drops: u64,
    /// 1-based attempt counter.
    pub attempt: u32,
    /// Latest state-machine outcome.
    pub state: SubmissionState,
}

/// Outcome of a reliably validated single transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReliableTxReceipt {
    /// Validated transaction hash (uppercase 64-hex).
    pub tx_hash: String,
    /// Validated ledger index holding `tx_hash`.
    pub ledger_index: u64,
    /// Validated `meta.TransactionResult` (e.g. `"tesSUCCESS"`).
    pub engine_result: String,
    /// Full validated `meta` JSON object.
    pub meta: Value,
    /// Full durable submission history across attempts.
    pub record: TxSubmissionRecord,
}

/// Outcome of a reliably validated `BatchV1_1` (`tfAllOrNothing`) submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReliableBatchReceipt {
    /// Verified outer + inner `BatchV1_1` proof (`ParentBatchID` + `tesSUCCESS`).
    pub batch: VerifiedBatchResult,
    /// Full durable submission history across attempts.
    pub record: TxSubmissionRecord,
}

/// Query validated `account_objects` (`type = "ticket"`) over any [`XrplRpcClient`] and
/// replace `pool`'s local queue with the authoritative unused ticket list.
pub fn refresh_ticket_pool_rpc(
    client: &dyn XrplRpcClient,
    address: &str,
    pool: &mut TicketPool,
) -> Result<usize, StewardError> {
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
                pool.replace_tickets(seqs);
                return Ok(pool.remaining());
            }
        }
    }
    Err(StewardError::TicketPoolExhausted(
        "account_objects ticket pagination exceeded 64 pages".into(),
    ))
}

/// Borrowed batch payload passed to [`TestnetSubmitter::submit_batch_reliable`].
pub struct BatchSubmitRequest<'a> {
    /// Outer `Batch` submitting/signing account (pays the combined outer fee).
    pub outer_signer: &'a StandAloneAccount,
    /// `2..=8` unsigned inner transaction JSON templates.
    pub inner_templates: Vec<Value>,
    /// Extra `BatchSigners` for any inner `Account` distinct from `outer_signer`.
    pub extra_signers: &'a [&'a StandAloneAccount],
    /// Optional per-inner base drop costs (defaults to `fee.base_fee_drops` per leg).
    pub inner_base_drops: Option<&'a [u64]>,
}

/// Ticket allocation strategy for [`TestnetSubmitter`] raw-JSON submission.
pub(crate) enum TicketSelection<'a> {
    None,
    Pool(&'a mut TicketPool),
    FixedSingle(u32),
}

/// In-flight or recently expired wave candidate state passed to reliable fallback retry.
pub(crate) struct RawTxRetrySeed {
    pub candidate_hashes: Vec<String>,
    pub seq_or_ticket: Option<SeqOrTicket>,
    pub submitted_at_ledger_a: u64,
    pub last_ledger_seq: u32,
    pub last_fee_drops: Option<u64>,
    pub confirmed_expired: bool,
}

/// In-flight or recently expired wave batch state passed to reliable fallback retry.
pub(crate) struct BatchRetrySeed {
    pub outer_ticket: Option<u32>,
    pub inner_accounts: Vec<String>,
    pub inner_tickets: Vec<u32>,
    pub candidate_outer_hashes: Vec<String>,
    pub reverted_outer_hashes: Vec<String>,
    pub inner_hashes_by_outer: BTreeMap<String, Vec<String>>,
    pub submitted_at_ledger_a: u64,
    pub last_ledger_seq: u32,
    pub last_fee_drops: Option<u64>,
    pub confirmed_expired: bool,
}

/// Parameters for [`TestnetSubmitter::submit_raw_json_reliable_with_selection`].
pub(crate) struct RawTxSubmitSpec<'a> {
    pub signer: &'a StandAloneAccount,
    pub tx_template: Value,
    pub base_drops_override: Option<u64>,
    pub require_tes_success: bool,
    pub seed: Option<RawTxRetrySeed>,
}

/// Reliable public-Testnet & stand-alone transaction submitter implementing the Phase 4a
/// fee-level, `LLS = A + 6`, `complete_ledgers`, and ticket-preserving retry state machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestnetSubmitter {
    /// Active submission & retry policy.
    pub policy: SubmitPolicy,
}

impl TestnetSubmitter {
    /// Construct a submitter with explicit [`SubmitPolicy`].
    #[must_use]
    pub const fn new(policy: SubmitPolicy) -> Self {
        Self { policy }
    }

    /// Submit an arbitrary JSON transaction reliably over `client`, handling `terQUEUED`,
    /// fee escalation (`telINSUF_FEE_P` / `telCAN_NOT_QUEUE*`), `terPRE_SEQ`/`terPRE_TICKET`,
    /// `tefPAST_SEQ`/`tefNO_TICKET` idempotency, and `tefMAX_LEDGER` expiry with continuous
    /// `complete_ledgers` verification.
    pub fn submit_raw_json_reliable(
        &self,
        client: &dyn XrplRpcClient,
        signer: &StandAloneAccount,
        tx_template: Value,
        ticket_pool: Option<&mut TicketPool>,
        base_drops_override: Option<u64>,
        require_tes_success: bool,
    ) -> Result<ReliableTxReceipt, StewardError> {
        let selection = match ticket_pool {
            Some(pool) => TicketSelection::Pool(pool),
            None => TicketSelection::None,
        };
        self.submit_raw_json_reliable_with_selection(
            client,
            RawTxSubmitSpec {
                signer,
                tx_template,
                base_drops_override,
                require_tes_success,
                seed: None,
            },
            selection,
        )
    }

    pub(crate) fn submit_raw_json_reliable_with_selection(
        &self,
        client: &dyn XrplRpcClient,
        spec: RawTxSubmitSpec<'_>,
        mut ticket_selection: TicketSelection<'_>,
    ) -> Result<ReliableTxReceipt, StewardError> {
        let RawTxSubmitSpec {
            signer,
            tx_template,
            base_drops_override,
            require_tes_success,
            seed,
        } = spec;
        let tx_kind = tx_template
            .get("TransactionType")
            .and_then(Value::as_str)
            .ok_or_else(|| StewardError::Protocol("tx template missing TransactionType".into()))?
            .to_string();
        let account = tx_template
            .get("Account")
            .and_then(Value::as_str)
            .ok_or_else(|| StewardError::Protocol("tx template missing Account".into()))?
            .to_string();

        let seeded_ticket = seed.as_ref().and_then(|s| match s.seq_or_ticket {
            Some(SeqOrTicket::Ticket(t)) => Some(t),
            _ => None,
        });
        let mut active_ticket = match &mut ticket_selection {
            TicketSelection::Pool(pool) => seeded_ticket.or_else(|| pool.pop()),
            TicketSelection::FixedSingle(t) => Some(*t),
            TicketSelection::None => seeded_ticket,
        };
        let mut prev_fee_drops: Option<u64> = seed.as_ref().and_then(|s| s.last_fee_drops);
        let mut record = TxSubmissionRecord {
            tx_kind: tx_kind.clone(),
            account: account.clone(),
            candidate_outer_hashes: seed
                .as_ref()
                .map(|s| s.candidate_hashes.clone())
                .unwrap_or_default(),
            reverted_outer_hashes: Vec::new(),
            inner_hashes: Vec::new(),
            outer_ticket_used: active_ticket,
            inner_tickets_used: Vec::new(),
            submitted_at_ledger_a: seed.as_ref().map_or(0, |s| s.submitted_at_ledger_a),
            last_ledger_seq: seed.as_ref().map_or(0, |s| s.last_ledger_seq),
            fee_drops: seed.as_ref().and_then(|s| s.last_fee_drops).unwrap_or(0),
            attempt: 0,
            state: SubmissionState::Pending {
                preliminary: String::new(),
            },
        };

        if let Some(ref s) = seed
            && !record.candidate_outer_hashes.is_empty()
        {
            if let Some((tx_hash, ledger_index, engine_result, meta)) = find_validated_candidate(
                client,
                &record.candidate_outer_hashes,
                &record.reverted_outer_hashes,
            )? {
                record.state = SubmissionState::Validated {
                    tx_hash: tx_hash.clone(),
                    ledger_index,
                    engine_result: engine_result.clone(),
                };
                if require_tes_success && engine_result != "tesSUCCESS" {
                    return Err(tx_failed_error(&tx_kind, &engine_result));
                }
                return Ok(ReliableTxReceipt {
                    tx_hash,
                    ledger_index,
                    engine_result,
                    meta,
                    record,
                });
            }
            if !s.confirmed_expired {
                match self.poll_candidates_until_final(client, &record)? {
                    PollOutcome::Validated {
                        tx_hash,
                        ledger_index,
                        engine_result,
                        meta,
                    } => {
                        record.state = SubmissionState::Validated {
                            tx_hash: tx_hash.clone(),
                            ledger_index,
                            engine_result: engine_result.clone(),
                        };
                        if require_tes_success && engine_result != "tesSUCCESS" {
                            return Err(tx_failed_error(&tx_kind, &engine_result));
                        }
                        return Ok(ReliableTxReceipt {
                            tx_hash,
                            ledger_index,
                            engine_result,
                            meta,
                            record,
                        });
                    }
                    PollOutcome::ExpiredConfirmed { observed_validated } => {
                        record.state = SubmissionState::ExpiredConfirmed {
                            observed_validated_ledger: observed_validated,
                        };
                    }
                    PollOutcome::HistoryGap {
                        start_ledger,
                        end_ledger,
                        complete_ledgers,
                    } => {
                        record.state = SubmissionState::HistoryGapBlocked {
                            start_ledger,
                            end_ledger,
                            complete_ledgers: complete_ledgers.clone(),
                        };
                        return Err(StewardError::HistoryGap {
                            start_ledger,
                            end_ledger,
                            complete_ledgers,
                        });
                    }
                }
            }
        }

        let max_attempts = self.policy.max_attempts.max(1);
        for attempt in 1..=max_attempts {
            record.attempt = attempt;
            let (validated_a, _) = query_validated_head_and_complete_ledgers(client)?;
            let lls = u32::try_from(validated_a.saturating_add(u64::from(self.policy.lls_offset)))
                .map_err(|_| StewardError::Protocol("LastLedgerSequence overflow".into()))?;
            let fee_snap = query_fee_snapshot(client);
            let base_drops = base_drops_override
                .unwrap_or(fee_snap.base_fee_drops)
                .max(fee_snap.base_fee_drops);
            let computed_fee = compute_scaled_fee_drops(
                base_drops,
                &fee_snap,
                self.policy.fee_safety_num,
                self.policy.fee_safety_den,
            );
            let fee_drops = escalate_fee(
                computed_fee,
                prev_fee_drops,
                base_drops,
                self.policy.retry_fee_bump_num,
                self.policy.retry_fee_bump_den,
            );
            prev_fee_drops = Some(fee_drops);

            let seq_or_ticket = match active_ticket {
                Some(ticket) => SeqOrTicket::Ticket(ticket),
                None => SeqOrTicket::Sequence(query_current_account_sequence(client, &account)?),
            };
            let prepared = prepare_raw_json_tx_for_network(
                signer,
                tx_template.clone(),
                client.network_id(),
                fee_drops,
                lls,
                seq_or_ticket,
            )?;

            record.outer_ticket_used = active_ticket;
            record.submitted_at_ledger_a = validated_a;
            record.last_ledger_seq = lls;
            record.fee_drops = fee_drops;
            if !record.candidate_outer_hashes.contains(&prepared.local_hash) {
                record
                    .candidate_outer_hashes
                    .push(prepared.local_hash.clone());
            }

            let submit_reply =
                client.rpc_call("submit", json!({ "tx_blob": prepared.blob_hex }))?;
            let preliminary = submit_reply
                .get("engine_result")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();

            if preliminary.starts_with("tes")
                || preliminary.starts_with("tec")
                || preliminary == "terQUEUED"
            {
                record.state = SubmissionState::Pending {
                    preliminary: preliminary.clone(),
                };
                if client.is_standalone() {
                    client.advance_ledger_if_standalone()?;
                    if preliminary == "terQUEUED" {
                        client.advance_ledger_if_standalone()?;
                    }
                }
                match self.poll_candidates_until_final(client, &record)? {
                    PollOutcome::Validated {
                        tx_hash,
                        ledger_index,
                        engine_result,
                        meta,
                    } => {
                        record.state = SubmissionState::Validated {
                            tx_hash: tx_hash.clone(),
                            ledger_index,
                            engine_result: engine_result.clone(),
                        };
                        if require_tes_success && engine_result != "tesSUCCESS" {
                            return Err(tx_failed_error(&tx_kind, &engine_result));
                        }
                        return Ok(ReliableTxReceipt {
                            tx_hash,
                            ledger_index,
                            engine_result,
                            meta,
                            record,
                        });
                    }
                    PollOutcome::ExpiredConfirmed { observed_validated } => {
                        record.state = SubmissionState::ExpiredConfirmed {
                            observed_validated_ledger: observed_validated,
                        };
                        if attempt < max_attempts {
                            record.state = SubmissionState::NeedsRetry {
                                reason: RetryReason::FeeEscalation {
                                    code: "tefMAX_LEDGER".into(),
                                },
                            };
                            continue;
                        }
                        return Err(tx_failed_error(&tx_kind, "tefMAX_LEDGER"));
                    }
                    PollOutcome::HistoryGap {
                        start_ledger,
                        end_ledger,
                        complete_ledgers,
                    } => {
                        record.state = SubmissionState::HistoryGapBlocked {
                            start_ledger,
                            end_ledger,
                            complete_ledgers: complete_ledgers.clone(),
                        };
                        return Err(StewardError::HistoryGap {
                            start_ledger,
                            end_ledger,
                            complete_ledgers,
                        });
                    }
                }
            }

            if is_fee_or_queue_retryable(&preliminary) {
                record.state = SubmissionState::NeedsRetry {
                    reason: RetryReason::FeeEscalation {
                        code: preliminary.clone(),
                    },
                };
                if attempt < max_attempts {
                    sleep_if_nonzero(self.policy.poll_interval);
                    continue;
                }
                return Err(tx_failed_error(&tx_kind, &preliminary));
            }

            if preliminary == "terPRE_SEQ" || preliminary == "terPRE_TICKET" {
                record.state = SubmissionState::NeedsRetry {
                    reason: RetryReason::SequenceOrTicketRefresh {
                        code: preliminary.clone(),
                    },
                };
                if attempt < max_attempts {
                    sleep_if_nonzero(self.policy.poll_interval);
                    continue;
                }
                return Err(tx_failed_error(&tx_kind, &preliminary));
            }

            if preliminary == "tefMAX_LEDGER" {
                if let Some((tx_hash, ledger_index, engine_result, meta)) =
                    find_validated_candidate(
                        client,
                        &record.candidate_outer_hashes,
                        &record.reverted_outer_hashes,
                    )?
                {
                    record.state = SubmissionState::Validated {
                        tx_hash: tx_hash.clone(),
                        ledger_index,
                        engine_result: engine_result.clone(),
                    };
                    if require_tes_success && engine_result != "tesSUCCESS" {
                        return Err(tx_failed_error(&tx_kind, &engine_result));
                    }
                    return Ok(ReliableTxReceipt {
                        tx_hash,
                        ledger_index,
                        engine_result,
                        meta,
                        record,
                    });
                }
                if attempt < max_attempts {
                    record.state = SubmissionState::NeedsRetry {
                        reason: RetryReason::FeeEscalation {
                            code: preliminary.clone(),
                        },
                    };
                    continue;
                }
                return Err(tx_failed_error(&tx_kind, &preliminary));
            }

            if matches!(
                preliminary.as_str(),
                "tefPAST_SEQ" | "tefNO_TICKET" | "tefALREADY"
            ) {
                if let Some((tx_hash, ledger_index, engine_result, meta)) =
                    find_validated_candidate(
                        client,
                        &record.candidate_outer_hashes,
                        &record.reverted_outer_hashes,
                    )?
                {
                    record.state = SubmissionState::Validated {
                        tx_hash: tx_hash.clone(),
                        ledger_index,
                        engine_result: engine_result.clone(),
                    };
                    if require_tes_success && engine_result != "tesSUCCESS" {
                        return Err(tx_failed_error(&tx_kind, &engine_result));
                    }
                    return Ok(ReliableTxReceipt {
                        tx_hash,
                        ledger_index,
                        engine_result,
                        meta,
                        record,
                    });
                }
                if attempt < max_attempts {
                    match &mut ticket_selection {
                        TicketSelection::None => {
                            if preliminary == "tefNO_TICKET"
                                && (active_ticket.is_some()
                                    || tx_template.get("TicketSequence").is_some())
                            {
                                record.state = SubmissionState::RejectedPermanent {
                                    engine_result: preliminary.clone(),
                                };
                                return Err(tx_failed_error(&tx_kind, &preliminary));
                            }
                        }
                        TicketSelection::Pool(pool) => {
                            let _ = refresh_ticket_pool_rpc(client, &account, pool)?;
                            if preliminary == "tefNO_TICKET" {
                                let Some(next_ticket) = pool.pop() else {
                                    return Err(StewardError::TicketPoolExhausted(format!(
                                        "ticket pool exhausted for {account} after tefNO_TICKET refresh"
                                    )));
                                };
                                active_ticket = Some(next_ticket);
                            } else {
                                active_ticket = pool.pop();
                            }
                        }
                        TicketSelection::FixedSingle(t) => {
                            if preliminary == "tefNO_TICKET" {
                                record.state = SubmissionState::RejectedPermanent {
                                    engine_result: preliminary.clone(),
                                };
                                return Err(tx_failed_error(&tx_kind, &preliminary));
                            }
                            active_ticket = Some(*t);
                        }
                    }
                    record.state = SubmissionState::NeedsRetry {
                        reason: RetryReason::SequenceOrTicketRefresh {
                            code: preliminary.clone(),
                        },
                    };
                    continue;
                }
                return Err(tx_failed_error(&tx_kind, &preliminary));
            }

            // Permanent rejection (tem*, telNETWORK_ID_MAKES_TX_NON_CANONICAL, etc.) — no retry.
            record.state = SubmissionState::RejectedPermanent {
                engine_result: preliminary.clone(),
            };
            return Err(tx_failed_error(&tx_kind, &preliminary));
        }

        Err(tx_failed_error(&tx_kind, "max_attempts_exhausted"))
    }

    /// Submit a standalone Standing Regent delegated transaction (`DelegateSet`), enforcing
    /// [`validate_regent_delegated_tx`] (no `Batch`, no self-payment/burn, no raw XRP drain)
    /// and paying `>= 1.25x` open-ledger fee via [`regent_delegated_fee_drops`].
    pub fn submit_regent_delegated_reliable(
        &self,
        client: &dyn XrplRpcClient,
        seat_address: &str,
        regent: &StandAloneAccount,
        tx_template: Value,
        ticket_pool: Option<&mut TicketPool>,
    ) -> Result<ReliableTxReceipt, StewardError> {
        let selection = match ticket_pool {
            Some(pool) => TicketSelection::Pool(pool),
            None => TicketSelection::None,
        };
        self.submit_regent_delegated_with_selection(
            client,
            seat_address,
            regent,
            tx_template,
            selection,
            None,
        )
    }

    pub(crate) fn submit_regent_delegated_with_selection(
        &self,
        client: &dyn XrplRpcClient,
        seat_address: &str,
        regent: &StandAloneAccount,
        mut tx_template: Value,
        ticket_selection: TicketSelection<'_>,
        seed: Option<RawTxRetrySeed>,
    ) -> Result<ReliableTxReceipt, StewardError> {
        {
            let obj = tx_template.as_object_mut().ok_or_else(|| {
                StewardError::RegentPolicyViolation(
                    "delegated transaction must be a JSON object".into(),
                )
            })?;
            obj.insert(
                "Account".to_string(),
                Value::String(seat_address.to_string()),
            );
            obj.insert(
                "Delegate".to_string(),
                Value::String(regent.address().to_string()),
            );
        }
        validate_regent_delegated_tx(&tx_template)?;
        let fee_snap = query_fee_snapshot(client);
        let regent_floor = regent_delegated_fee_drops(fee_snap.base_fee_drops, &fee_snap);
        self.submit_raw_json_reliable_with_selection(
            client,
            RawTxSubmitSpec {
                signer: regent,
                tx_template,
                base_drops_override: Some(regent_floor),
                require_tes_success: true,
                seed,
            },
            ticket_selection,
        )
    }

    /// Submit an atomic `BatchV1_1` (`tfAllOrNothing`) envelope over `2..=8` inner legs
    /// reliably with outer + inner `TicketSequence` (`Sequence: 0`) so:
    /// - `tefMAX_LEDGER` expiry preserves every inner ticket and pre-computed inner hash verbatim.
    /// - Outer-`tesSUCCESS` + inner-revert allocates a fresh outer ticket while reusing unconsumed
    ///   inner tickets/hashes.
    /// - Every inner leg is verified (`validated == true`, `ParentBatchID == outer_hash`,
    ///   `meta.TransactionResult == "tesSUCCESS"`).
    pub fn submit_batch_reliable(
        &self,
        client: &dyn XrplRpcClient,
        request: BatchSubmitRequest<'_>,
        outer_ticket_pool: &mut TicketPool,
        inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
    ) -> Result<ReliableBatchReceipt, StewardError> {
        self.submit_batch_reliable_seeded(
            client,
            request,
            outer_ticket_pool,
            inner_ticket_pools,
            None,
        )
    }

    pub(crate) fn submit_batch_reliable_seeded(
        &self,
        client: &dyn XrplRpcClient,
        request: BatchSubmitRequest<'_>,
        outer_ticket_pool: &mut TicketPool,
        inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
        seed: Option<BatchRetrySeed>,
    ) -> Result<ReliableBatchReceipt, StewardError> {
        let BatchSubmitRequest {
            outer_signer,
            inner_templates,
            extra_signers,
            inner_base_drops,
        } = request;

        let max_attempts = self.policy.max_attempts.max(1);
        let mut inner_accounts = Vec::with_capacity(inner_templates.len());
        let mut inner_seq_specs = Vec::with_capacity(inner_templates.len());
        let mut inner_tickets_used = Vec::with_capacity(inner_templates.len());
        let mut active_outer_ticket_opt: Option<u32>;
        let mut prev_fee_drops: Option<u64>;
        let mut inner_hashes_by_outer: BTreeMap<String, Vec<String>>;
        let mut record: TxSubmissionRecord;

        if let Some(s) = seed {
            if s.inner_tickets.len() != inner_templates.len()
                || s.inner_accounts.len() != inner_templates.len()
            {
                return Err(StewardError::Protocol(
                    "batch retry seed inner ticket length mismatch".into(),
                ));
            }
            active_outer_ticket_opt = s.outer_ticket;
            inner_accounts = s.inner_accounts;
            inner_tickets_used = s.inner_tickets;
            inner_seq_specs = inner_tickets_used
                .iter()
                .map(|&t| SeqOrTicket::Ticket(t))
                .collect();
            prev_fee_drops = s.last_fee_drops;
            inner_hashes_by_outer = s.inner_hashes_by_outer;
            let initial_inners = s
                .candidate_outer_hashes
                .last()
                .and_then(|h| inner_hashes_by_outer.get(h))
                .cloned()
                .unwrap_or_default();
            record = TxSubmissionRecord {
                tx_kind: "Batch".to_string(),
                account: outer_signer.address().to_string(),
                candidate_outer_hashes: s.candidate_outer_hashes,
                reverted_outer_hashes: s.reverted_outer_hashes,
                inner_hashes: initial_inners,
                outer_ticket_used: active_outer_ticket_opt,
                inner_tickets_used: inner_tickets_used.clone(),
                submitted_at_ledger_a: s.submitted_at_ledger_a,
                last_ledger_seq: s.last_ledger_seq,
                fee_drops: prev_fee_drops.unwrap_or(0),
                attempt: 0,
                state: SubmissionState::Pending {
                    preliminary: String::new(),
                },
            };

            if !record.candidate_outer_hashes.is_empty() {
                let mut precheck_reverted = false;
                if let Some((outer_hash, ledger_index, outer_result, _)) = find_validated_candidate(
                    client,
                    &record.candidate_outer_hashes,
                    &record.reverted_outer_hashes,
                )? {
                    match finalize_validated_batch_outer(
                        client,
                        outer_hash,
                        ledger_index,
                        outer_result,
                        &inner_hashes_by_outer,
                        &mut record,
                    )? {
                        BatchVerifyOutcome::Validated(receipt) => return Ok(receipt),
                        BatchVerifyOutcome::Reverted {
                            failed_outer,
                            inner_hash,
                            detail,
                        } => {
                            if max_attempts <= 1 {
                                return Err(StewardError::BatchInnerFailed {
                                    outer_hash: failed_outer,
                                    inner_hash,
                                    detail,
                                });
                            }
                            active_outer_ticket_opt = None;
                            precheck_reverted = true;
                        }
                    }
                }
                if !s.confirmed_expired && !precheck_reverted {
                    match self.poll_candidates_until_final(client, &record)? {
                        PollOutcome::Validated {
                            tx_hash,
                            ledger_index,
                            engine_result,
                            ..
                        } => match finalize_validated_batch_outer(
                            client,
                            tx_hash,
                            ledger_index,
                            engine_result,
                            &inner_hashes_by_outer,
                            &mut record,
                        )? {
                            BatchVerifyOutcome::Validated(receipt) => return Ok(receipt),
                            BatchVerifyOutcome::Reverted {
                                failed_outer,
                                inner_hash,
                                detail,
                            } => {
                                if max_attempts <= 1 {
                                    return Err(StewardError::BatchInnerFailed {
                                        outer_hash: failed_outer,
                                        inner_hash,
                                        detail,
                                    });
                                }
                                active_outer_ticket_opt = None;
                            }
                        },
                        PollOutcome::ExpiredConfirmed { observed_validated } => {
                            record.state = SubmissionState::ExpiredConfirmed {
                                observed_validated_ledger: observed_validated,
                            };
                        }
                        PollOutcome::HistoryGap {
                            start_ledger,
                            end_ledger,
                            complete_ledgers,
                        } => {
                            record.state = SubmissionState::HistoryGapBlocked {
                                start_ledger,
                                end_ledger,
                                complete_ledgers: complete_ledgers.clone(),
                            };
                            return Err(StewardError::HistoryGap {
                                start_ledger,
                                end_ledger,
                                complete_ledgers,
                            });
                        }
                    }
                }
            }
        } else {
            let initial_outer = outer_ticket_pool.pop().ok_or_else(|| {
                StewardError::TicketPoolExhausted(format!(
                    "no outer ticket available for {}",
                    outer_signer.address()
                ))
            })?;
            active_outer_ticket_opt = Some(initial_outer);

            // Allocate stable per-inner tickets once so inner hashes never drift across retries.
            for inner in &inner_templates {
                let acct = inner
                    .get("Account")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        StewardError::Protocol("inner Batch tx missing Account".into())
                    })?;
                let ticket = if acct == outer_signer.address() {
                    outer_ticket_pool.pop()
                } else {
                    inner_ticket_pools.get_mut(acct).and_then(TicketPool::pop)
                }
                .ok_or_else(|| {
                    StewardError::TicketPoolExhausted(format!(
                        "no inner Batch ticket available for {acct}"
                    ))
                })?;
                inner_accounts.push(acct.to_string());
                inner_seq_specs.push(SeqOrTicket::Ticket(ticket));
                inner_tickets_used.push(ticket);
            }
            prev_fee_drops = None;
            inner_hashes_by_outer = BTreeMap::new();
            record = TxSubmissionRecord {
                tx_kind: "Batch".to_string(),
                account: outer_signer.address().to_string(),
                candidate_outer_hashes: Vec::new(),
                reverted_outer_hashes: Vec::new(),
                inner_hashes: Vec::new(),
                outer_ticket_used: Some(initial_outer),
                inner_tickets_used: inner_tickets_used.clone(),
                submitted_at_ledger_a: 0,
                last_ledger_seq: 0,
                fee_drops: 0,
                attempt: 0,
                state: SubmissionState::Pending {
                    preliminary: String::new(),
                },
            };
        }

        let mut active_outer_ticket = match active_outer_ticket_opt {
            Some(t) => t,
            None => outer_ticket_pool.pop().ok_or_else(|| {
                StewardError::TicketPoolExhausted(format!(
                    "no outer ticket available for {}",
                    outer_signer.address()
                ))
            })?,
        };

        for attempt in 1..=max_attempts {
            record.attempt = attempt;
            let (validated_a, _) = query_validated_head_and_complete_ledgers(client)?;
            let lls = u32::try_from(validated_a.saturating_add(u64::from(self.policy.lls_offset)))
                .map_err(|_| StewardError::Protocol("Batch LastLedgerSequence overflow".into()))?;
            let fee_snap = query_fee_snapshot(client);
            let default_inners = vec![fee_snap.base_fee_drops; inner_templates.len()];
            let inner_costs = inner_base_drops.unwrap_or(&default_inners);
            // Count distinct extra signers to size the XLS-56 outer fee accurately.
            let extra_signer_count = count_extra_signers(outer_signer.address(), &inner_templates);
            let batch_base =
                batch_base_fee_drops(extra_signer_count, inner_costs, fee_snap.base_fee_drops);
            let computed_fee = compute_scaled_fee_drops(
                batch_base,
                &fee_snap,
                self.policy.fee_safety_num,
                self.policy.fee_safety_den,
            );
            let fee_drops = escalate_fee(
                computed_fee,
                prev_fee_drops,
                batch_base,
                self.policy.retry_fee_bump_num,
                self.policy.retry_fee_bump_den,
            );
            prev_fee_drops = Some(fee_drops);

            let prepared = prepare_batch_all_or_nothing_for_network(
                outer_signer,
                inner_templates.clone(),
                extra_signers,
                &inner_seq_specs,
                BatchEnvelopeParams {
                    network_id: client.network_id(),
                    outer_seq_or_ticket: SeqOrTicket::Ticket(active_outer_ticket),
                    fee_drops,
                    last_ledger_seq: lls,
                },
            )?;

            record.outer_ticket_used = Some(active_outer_ticket);
            record.submitted_at_ledger_a = validated_a;
            record.last_ledger_seq = lls;
            record.fee_drops = fee_drops;
            record.inner_hashes = prepared.inner_hashes.clone();
            inner_hashes_by_outer
                .insert(prepared.outer_hash.clone(), prepared.inner_hashes.clone());
            if !record.candidate_outer_hashes.contains(&prepared.outer_hash) {
                record
                    .candidate_outer_hashes
                    .push(prepared.outer_hash.clone());
            }

            let submit_reply =
                client.rpc_call("submit", json!({ "tx_blob": prepared.outer_blob_hex }))?;
            let preliminary = submit_reply
                .get("engine_result")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();

            if preliminary.starts_with("tes")
                || preliminary.starts_with("tec")
                || preliminary == "terQUEUED"
            {
                record.state = SubmissionState::Pending {
                    preliminary: preliminary.clone(),
                };
                if client.is_standalone() {
                    client.advance_ledger_if_standalone()?;
                    if preliminary == "terQUEUED" {
                        client.advance_ledger_if_standalone()?;
                    }
                }
                match self.poll_candidates_until_final(client, &record)? {
                    PollOutcome::Validated {
                        tx_hash: outer_hash,
                        ledger_index: outer_ledger_index,
                        engine_result: outer_result,
                        ..
                    } => match finalize_validated_batch_outer(
                        client,
                        outer_hash,
                        outer_ledger_index,
                        outer_result,
                        &inner_hashes_by_outer,
                        &mut record,
                    )? {
                        BatchVerifyOutcome::Validated(receipt) => return Ok(receipt),
                        BatchVerifyOutcome::Reverted {
                            failed_outer,
                            inner_hash,
                            detail,
                        } => {
                            if attempt < max_attempts {
                                active_outer_ticket = outer_ticket_pool.pop().ok_or_else(|| {
                                    StewardError::TicketPoolExhausted(format!(
                                        "no replacement outer ticket after Batch inner revert on {failed_outer}"
                                    ))
                                })?;
                                continue;
                            }
                            return Err(StewardError::BatchInnerFailed {
                                outer_hash: failed_outer,
                                inner_hash,
                                detail,
                            });
                        }
                    },
                    PollOutcome::ExpiredConfirmed { observed_validated } => {
                        record.state = SubmissionState::ExpiredConfirmed {
                            observed_validated_ledger: observed_validated,
                        };
                        if attempt < max_attempts {
                            // Outer & inner tickets were NOT consumed — keep all tickets intact!
                            record.state = SubmissionState::NeedsRetry {
                                reason: RetryReason::FeeEscalation {
                                    code: "tefMAX_LEDGER".into(),
                                },
                            };
                            continue;
                        }
                        return Err(tx_failed_error("Batch", "tefMAX_LEDGER"));
                    }
                    PollOutcome::HistoryGap {
                        start_ledger,
                        end_ledger,
                        complete_ledgers,
                    } => {
                        record.state = SubmissionState::HistoryGapBlocked {
                            start_ledger,
                            end_ledger,
                            complete_ledgers: complete_ledgers.clone(),
                        };
                        return Err(StewardError::HistoryGap {
                            start_ledger,
                            end_ledger,
                            complete_ledgers,
                        });
                    }
                }
            }

            if is_fee_or_queue_retryable(&preliminary) {
                record.state = SubmissionState::NeedsRetry {
                    reason: RetryReason::FeeEscalation {
                        code: preliminary.clone(),
                    },
                };
                if attempt < max_attempts {
                    sleep_if_nonzero(self.policy.poll_interval);
                    continue;
                }
                return Err(tx_failed_error("Batch", &preliminary));
            }

            if preliminary == "terPRE_SEQ" || preliminary == "terPRE_TICKET" {
                record.state = SubmissionState::NeedsRetry {
                    reason: RetryReason::SequenceOrTicketRefresh {
                        code: preliminary.clone(),
                    },
                };
                if attempt < max_attempts {
                    sleep_if_nonzero(self.policy.poll_interval);
                    continue;
                }
                return Err(tx_failed_error("Batch", &preliminary));
            }

            if matches!(
                preliminary.as_str(),
                "tefPAST_SEQ" | "tefNO_TICKET" | "tefALREADY" | "tefMAX_LEDGER"
            ) {
                // Check idempotently whether an earlier candidate outer + inners already landed!
                let mut reverted_candidate = false;
                if let Some((outer_hash, ledger_index, engine_result, _)) =
                    find_validated_candidate(
                        client,
                        &record.candidate_outer_hashes,
                        &record.reverted_outer_hashes,
                    )?
                {
                    match finalize_validated_batch_outer(
                        client,
                        outer_hash,
                        ledger_index,
                        engine_result,
                        &inner_hashes_by_outer,
                        &mut record,
                    )? {
                        BatchVerifyOutcome::Validated(receipt) => return Ok(receipt),
                        BatchVerifyOutcome::Reverted {
                            failed_outer,
                            inner_hash,
                            detail,
                        } => {
                            if attempt >= max_attempts {
                                return Err(StewardError::BatchInnerFailed {
                                    outer_hash: failed_outer,
                                    inner_hash,
                                    detail,
                                });
                            }
                            reverted_candidate = true;
                        }
                    }
                }
                if attempt < max_attempts {
                    if preliminary == "tefNO_TICKET" {
                        refresh_batch_tickets_after_tef_no_ticket(
                            client,
                            outer_signer.address(),
                            outer_ticket_pool,
                            inner_ticket_pools,
                            &mut BatchTicketHandles {
                                active_outer_ticket: &mut active_outer_ticket,
                                inner_accounts: &inner_accounts,
                                inner_seq_specs: &mut inner_seq_specs,
                                record: &mut record,
                            },
                        )?;
                    } else if reverted_candidate {
                        active_outer_ticket = outer_ticket_pool.pop().ok_or_else(|| {
                            StewardError::TicketPoolExhausted(format!(
                                "no replacement outer ticket after reverted candidate for {}",
                                outer_signer.address()
                            ))
                        })?;
                    }
                    record.state = SubmissionState::NeedsRetry {
                        reason: RetryReason::SequenceOrTicketRefresh {
                            code: preliminary.clone(),
                        },
                    };
                    continue;
                }
                return Err(tx_failed_error("Batch", &preliminary));
            }

            record.state = SubmissionState::RejectedPermanent {
                engine_result: preliminary.clone(),
            };
            return Err(tx_failed_error("Batch", &preliminary));
        }

        Err(tx_failed_error("Batch", "max_attempts_exhausted"))
    }

    fn poll_candidates_until_final(
        &self,
        client: &dyn XrplRpcClient,
        record: &TxSubmissionRecord,
    ) -> Result<PollOutcome, StewardError> {
        if !client.is_standalone() && !self.policy.poll_interval.is_zero() {
            std::thread::sleep(Duration::from_millis(1_000));
        }
        let max_polls = self.policy.max_polls_per_attempt.max(1);
        for poll_idx in 0..max_polls {
            if let Some((tx_hash, ledger_index, engine_result, meta)) =
                find_validated_candidate_with_lookup(
                    client,
                    &record.candidate_outer_hashes,
                    &record.reverted_outer_hashes,
                    false,
                )?
            {
                return Ok(PollOutcome::Validated {
                    tx_hash,
                    ledger_index,
                    engine_result,
                    meta,
                });
            }

            let (validated_seq, complete_ledgers) =
                query_validated_head_and_complete_ledgers(client)?;
            if validated_seq > u64::from(record.last_ledger_seq) {
                // Re-check every candidate via archival failover once AFTER observing
                // validated_seq > LLS so a race or pruned node never misclassifies expiry.
                if let Some((tx_hash, ledger_index, engine_result, meta)) =
                    find_validated_candidate(
                        client,
                        &record.candidate_outer_hashes,
                        &record.reverted_outer_hashes,
                    )?
                {
                    return Ok(PollOutcome::Validated {
                        tx_hash,
                        ledger_index,
                        engine_result,
                        meta,
                    });
                }
                let start = record.submitted_at_ledger_a;
                let end = u64::from(record.last_ledger_seq);
                if complete_ledgers_covers(&complete_ledgers, start, end) {
                    return Ok(PollOutcome::ExpiredConfirmed {
                        observed_validated: validated_seq,
                    });
                }
                return Ok(PollOutcome::HistoryGap {
                    start_ledger: start,
                    end_ledger: end,
                    complete_ledgers,
                });
            }

            if poll_idx + 1 < max_polls {
                sleep_if_nonzero(self.policy.poll_interval);
            }
        }
        Err(StewardError::Protocol(format!(
            "polling timed out before validated ledger passed LastLedgerSequence {}",
            record.last_ledger_seq
        )))
    }
}

enum PollOutcome {
    Validated {
        tx_hash: String,
        ledger_index: u64,
        engine_result: String,
        meta: Value,
    },
    ExpiredConfirmed {
        observed_validated: u64,
    },
    HistoryGap {
        start_ledger: u64,
        end_ledger: u64,
        complete_ledgers: String,
    },
}

#[allow(clippy::large_enum_variant)]
enum BatchVerifyOutcome {
    Validated(ReliableBatchReceipt),
    Reverted {
        failed_outer: String,
        inner_hash: String,
        detail: String,
    },
}

struct BatchTicketHandles<'a> {
    active_outer_ticket: &'a mut u32,
    inner_accounts: &'a [String],
    inner_seq_specs: &'a mut Vec<SeqOrTicket>,
    record: &'a mut TxSubmissionRecord,
}

fn finalize_validated_batch_outer(
    client: &dyn XrplRpcClient,
    outer_hash: String,
    outer_ledger_index: u64,
    outer_result: String,
    inner_hashes_by_outer: &BTreeMap<String, Vec<String>>,
    record: &mut TxSubmissionRecord,
) -> Result<BatchVerifyOutcome, StewardError> {
    if outer_result != "tesSUCCESS" {
        record.state = SubmissionState::RejectedPermanent {
            engine_result: outer_result.clone(),
        };
        return Err(tx_failed_error("Batch", &outer_result));
    }
    let expected_inners = inner_hashes_by_outer
        .get(&outer_hash)
        .unwrap_or(&record.inner_hashes);
    match verify_batch_inners_rpc(client, &outer_hash, expected_inners) {
        Ok(inners) => {
            record.state = SubmissionState::Validated {
                tx_hash: outer_hash.clone(),
                ledger_index: outer_ledger_index,
                engine_result: outer_result,
            };
            Ok(BatchVerifyOutcome::Validated(ReliableBatchReceipt {
                batch: VerifiedBatchResult {
                    outer_hash,
                    ledger_index: outer_ledger_index,
                    inners,
                },
                record: record.clone(),
            }))
        }
        Err(StewardError::BatchInnerFailed {
            outer_hash: failed_outer,
            inner_hash,
            detail,
        }) => {
            if !record.reverted_outer_hashes.contains(&failed_outer) {
                record.reverted_outer_hashes.push(failed_outer.clone());
            }
            record.state = SubmissionState::NeedsRetry {
                reason: RetryReason::BatchInnerReverted {
                    outer_hash: failed_outer.clone(),
                },
            };
            Ok(BatchVerifyOutcome::Reverted {
                failed_outer,
                inner_hash,
                detail,
            })
        }
        Err(err) => Err(err),
    }
}

fn refresh_batch_tickets_after_tef_no_ticket(
    client: &dyn XrplRpcClient,
    outer_addr: &str,
    outer_ticket_pool: &mut TicketPool,
    inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
    handles: &mut BatchTicketHandles<'_>,
) -> Result<(), StewardError> {
    let _ = refresh_ticket_pool_rpc(client, outer_addr, outer_ticket_pool)?;
    let mut seen_extra = BTreeSet::new();
    for acct in handles.inner_accounts {
        if acct != outer_addr
            && seen_extra.insert(acct.as_str())
            && let Some(pool) = inner_ticket_pools.get_mut(acct)
        {
            let _ = refresh_ticket_pool_rpc(client, acct, pool)?;
        }
    }

    // Reserve every still-live outer and inner ticket before popping replacements so
    // an unused inner ticket from the same signer can never collide with a new pop.
    let mut stale_inners = vec![false; handles.inner_seq_specs.len()];
    for (idx, acct) in handles.inner_accounts.iter().enumerate() {
        let cur_ticket = handles.record.inner_tickets_used[idx];
        let pool = if acct == outer_addr {
            Some(&mut *outer_ticket_pool)
        } else {
            inner_ticket_pools.get_mut(acct)
        };
        if !pool.is_some_and(|p| p.remove_ticket(cur_ticket)) {
            stale_inners[idx] = true;
        }
    }
    let outer_still_valid = outer_ticket_pool.remove_ticket(*handles.active_outer_ticket);

    for (idx, acct) in handles.inner_accounts.iter().enumerate() {
        if !stale_inners[idx] {
            continue;
        }
        let replacement = if acct == outer_addr {
            outer_ticket_pool.pop()
        } else {
            inner_ticket_pools.get_mut(acct).and_then(TicketPool::pop)
        }
        .ok_or_else(|| {
            StewardError::TicketPoolExhausted(format!(
                "no replacement inner Batch ticket after tefNO_TICKET refresh for {acct}"
            ))
        })?;
        handles.inner_seq_specs[idx] = SeqOrTicket::Ticket(replacement);
        handles.record.inner_tickets_used[idx] = replacement;
    }

    if !outer_still_valid {
        *handles.active_outer_ticket = outer_ticket_pool.pop().ok_or_else(|| {
            StewardError::TicketPoolExhausted(format!(
                "no outer ticket after tefNO_TICKET refresh for {outer_addr}"
            ))
        })?;
    }
    Ok(())
}

fn is_fee_or_queue_retryable(code: &str) -> bool {
    matches!(
        code,
        "telINSUF_FEE_P"
            | "telCAN_NOT_QUEUE"
            | "telCAN_NOT_QUEUE_FEE"
            | "telCAN_NOT_QUEUE_FULL"
            | "telCAN_NOT_QUEUE_BALANCE"
            | "telCAN_NOT_QUEUE_BLOCKED"
    )
}

fn escalate_fee(
    computed_fee: u64,
    prev_fee: Option<u64>,
    base_drops: u64,
    bump_num: u64,
    bump_den: u64,
) -> u64 {
    let cap_drops = base_drops
        .max(10)
        .saturating_mul(crate::codec::FEE_SPIKE_CAP_MULTIPLIER);
    let bumped = match prev_fee {
        Some(prev) => {
            let num = u128::from(prev) * u128::from(bump_num.max(1));
            let den = u128::from(bump_den.max(1));
            let next = u64::try_from(num.div_ceil(den)).unwrap_or(cap_drops);
            computed_fee.max(next.max(prev.saturating_add(1)))
        }
        None => computed_fee,
    };
    bumped.min(cap_drops)
}

fn count_extra_signers(outer_addr: &str, inners: &[Value]) -> usize {
    let mut distinct = std::collections::BTreeSet::<&str>::new();
    for inner in inners {
        if let Some(acct) = inner.get("Account").and_then(Value::as_str)
            && acct != outer_addr
        {
            distinct.insert(acct);
        }
    }
    distinct.len()
}

fn query_fee_snapshot(client: &dyn XrplRpcClient) -> FeeSnapshot {
    client
        .rpc_call("fee", json!({}))
        .map(|reply| FeeSnapshot::from_fee_rpc(&reply))
        .unwrap_or_default()
}

fn query_current_account_sequence(
    client: &dyn XrplRpcClient,
    address: &str,
) -> Result<u32, StewardError> {
    let reply = client.rpc_call(
        "account_info",
        json!({ "account": address, "ledger_index": "current" }),
    )?;
    let seq = reply
        .get("account_data")
        .and_then(|d| d.get("Sequence"))
        .and_then(Value::as_u64)
        .ok_or_else(|| StewardError::Protocol("account_info missing Sequence".into()))?;
    u32::try_from(seq).map_err(|_| StewardError::Protocol(format!("Sequence {seq} overflows u32")))
}

fn query_validated_head_and_complete_ledgers(
    client: &dyn XrplRpcClient,
) -> Result<(u64, String), StewardError> {
    let info_reply = client.rpc_call("server_info", json!({}))?;
    let info = info_reply
        .get("info")
        .ok_or_else(|| StewardError::Protocol("server_info missing info".into()))?;
    let complete_ledgers = info
        .get("complete_ledgers")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(seq) = info
        .get("validated_ledger")
        .and_then(|v| v.get("seq"))
        .and_then(Value::as_u64)
    {
        return Ok((seq, complete_ledgers));
    }
    let ledger = client.rpc_call(
        "ledger",
        json!({
            "ledger_index": "validated",
            "transactions": false,
            "expand": false
        }),
    )?;
    let seq = ledger
        .get("ledger")
        .and_then(|l| {
            l.get("ledger_index").and_then(Value::as_u64).or_else(|| {
                l.get("ledger_index")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
            })
        })
        .or_else(|| ledger.get("ledger_index").and_then(Value::as_u64))
        .ok_or_else(|| StewardError::Protocol("missing validated ledger sequence".into()))?;
    Ok((seq, complete_ledgers))
}

fn find_validated_candidate(
    client: &dyn XrplRpcClient,
    candidate_hashes: &[String],
    excluded_reverted_hashes: &[String],
) -> Result<Option<(String, u64, String, Value)>, StewardError> {
    find_validated_candidate_with_lookup(client, candidate_hashes, excluded_reverted_hashes, true)
}

fn find_validated_candidate_with_lookup(
    client: &dyn XrplRpcClient,
    candidate_hashes: &[String],
    excluded_reverted_hashes: &[String],
    use_archival_failover: bool,
) -> Result<Option<(String, u64, String, Value)>, StewardError> {
    for hash in candidate_hashes.iter().rev() {
        if excluded_reverted_hashes.iter().any(|ex| ex == hash) {
            continue;
        }
        let reply = if use_archival_failover {
            client.lookup_tx(hash)
        } else {
            client.rpc_call("tx", json!({ "transaction": hash }))
        };
        match reply {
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
                    let meta = tx_reply.get("meta").cloned().unwrap_or(Value::Null);
                    let engine_result = meta
                        .get("TransactionResult")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    return Ok(Some((hash.clone(), ledger_index, engine_result, meta)));
                }
            }
            Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
            | Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
                if error == "txnNotFound" || error == "lgrNotFound" => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

fn verify_batch_inners_rpc(
    client: &dyn XrplRpcClient,
    outer_hash: &str,
    inner_hashes: &[String],
) -> Result<Vec<VerifiedBatchInner>, StewardError> {
    let mut inners = Vec::with_capacity(inner_hashes.len());
    for inner_hash in inner_hashes {
        let inner_tx = match client.lookup_tx(inner_hash) {
            Ok(v) => v,
            Err(err) => {
                return Err(StewardError::BatchInnerFailed {
                    outer_hash: outer_hash.to_string(),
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
        if !validated || !parent_id.eq_ignore_ascii_case(outer_hash) || inner_result != "tesSUCCESS"
        {
            return Err(StewardError::BatchInnerFailed {
                outer_hash: outer_hash.to_string(),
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
    Ok(inners)
}

fn tx_failed_error(tx_type: &str, result: &str) -> StewardError {
    StewardError::StandAlone(StandAloneError::TxFailed {
        tx_type: tx_type.to_string(),
        result: result.to_string(),
    })
}

fn sleep_if_nonzero(dur: Duration) {
    if !dur.is_zero() {
        std::thread::sleep(dur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::payment_iou_json;
    use league_ledger::TESTNET_REQUIRED_AMENDMENTS;
    use std::cell::{Cell, RefCell};

    struct ScriptedTransport<F>(RefCell<F>);
    impl<F: FnMut(&str, &str, &Value) -> Result<Value, String>> Transport for ScriptedTransport<F> {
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

    fn fast_policy() -> SubmitPolicy {
        SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 6,
            max_attempts: 4,
            ..SubmitPolicy::default()
        }
    }

    fn testnet_info_reply(seq: u64, complete_ledgers: &str) -> Value {
        json!({
            "result": {
                "status": "success",
                "info": {
                    "network_id": 1,
                    "complete_ledgers": complete_ledgers,
                    "validated_ledger": { "seq": seq }
                }
            }
        })
    }

    fn live_fee_reply() -> Value {
        json!({
            "result": {
                "status": "success",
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
            }
        })
    }

    #[test]
    fn testnet_submitter_handles_ter_queued_and_fee_escalation_without_burning_ticket() {
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("acct: {e}"));
        let submit_count = Cell::new(0_u32);
        let tx_polls = Cell::new(0_u32);
        let submitted_blobs = RefCell::new(Vec::<String>::new());

        let t =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(10_000, "1000-10000")),
                    "fee" => Ok(live_fee_reply()),
                    "submit" => {
                        let n = submit_count.get() + 1;
                        submit_count.set(n);
                        submitted_blobs
                            .borrow_mut()
                            .push(params["tx_blob"].as_str().unwrap_or_default().to_string());
                        if n == 1 {
                            Ok(json!({ "result": { "engine_result": "telINSUF_FEE_P" } }))
                        } else {
                            Ok(json!({ "result": { "engine_result": "terQUEUED" } }))
                        }
                    }
                    "tx" => {
                        let p = tx_polls.get() + 1;
                        tx_polls.set(p);
                        if p == 1 {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        } else {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 10_002,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        }
                    }
                    _ => Err(format!("unexpected {method}")),
                },
            ));

        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        assert_eq!(client.network_id(), TESTNET_NETWORK_ID);
        assert!(!client.is_standalone());

        let mut pool = TicketPool::default();
        pool.replace_tickets(vec![70, 71]);
        let submitter = TestnetSubmitter::new(fast_policy());
        let receipt = submitter
            .submit_raw_json_reliable(
                &client,
                &acct,
                json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                Some(&mut pool),
                None,
                true,
            )
            .unwrap_or_else(|e| panic!("submit: {e}"));

        assert_eq!(receipt.engine_result, "tesSUCCESS");
        assert_eq!(receipt.ledger_index, 10_002);
        assert_eq!(receipt.record.attempt, 2);
        assert_eq!(receipt.record.outer_ticket_used, Some(70));
        // Ticket 71 was NOT burned during telINSUF_FEE_P retry!
        assert_eq!(pool.remaining(), 1);
        assert_eq!(receipt.record.last_ledger_seq, 10_006);
        assert_eq!(receipt.record.fee_drops, 18); // 12 * 3/2 = 18
        assert_eq!(receipt.record.candidate_outer_hashes.len(), 2);
    }

    #[test]
    fn expiry_requires_continuous_complete_ledgers_and_blocks_on_history_gap() {
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("acct: {e}"));
        let head = Cell::new(20_000_u64);
        let gap_mode = Cell::new(true);

        let t = ScriptedTransport(RefCell::new(|_url: &str, method: &str, _params: &Value| {
            match method {
                "server_info" => {
                    let seq = head.get();
                    let cl = if gap_mode.get() {
                        // Pruned before 20_002 -> does NOT cover [20000..=20006]!
                        format!("20002-{seq}")
                    } else {
                        format!("16111-{seq}")
                    };
                    Ok(testnet_info_reply(seq, &cl))
                }
                "fee" => Ok(live_fee_reply()),
                "account_info" => Ok(json!({ "result": { "account_data": { "Sequence": 5 } } })),
                "submit" => {
                    head.set(head.get() + 10);
                    Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                }
                "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                _ => Err(format!("unexpected {method}")),
            }
        }));

        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(fast_policy());

        // History gap blocks declaring tefMAX_LEDGER expiry (fail closed!).
        let Err(err) = submitter.submit_raw_json_reliable(
            &client,
            &acct,
            json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
            None,
            None,
            true,
        ) else {
            panic!("history gap must fail closed");
        };
        assert!(matches!(err, StewardError::HistoryGap { .. }), "{err}");

        // With continuous coverage over [20000..=20006], expiry retries up to max_attempts then fails tefMAX_LEDGER.
        gap_mode.set(false);
        head.set(20_000);
        let Err(err2) = submitter.submit_raw_json_reliable(
            &client,
            &acct,
            json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
            None,
            None,
            true,
        ) else {
            panic!("persistent expiry must return TxFailed");
        };
        assert!(err2.to_string().contains("tefMAX_LEDGER"), "{err2}");
    }

    #[test]
    fn batch_reliable_recovers_from_outer_success_inner_revert_reusing_inner_tickets() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s: {e}"));
        let seat = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("seat: {e}"));
        let outer_hashes = RefCell::new(Vec::<String>::new());
        let attempt_num = Cell::new(0_u32);

        let t = ScriptedTransport(RefCell::new(|_url: &str, method: &str, params: &Value| {
            match method {
                "server_info" => Ok(testnet_info_reply(30_000, "1000-30000")),
                "fee" => Ok(live_fee_reply()),
                "submit" => {
                    let n = attempt_num.get() + 1;
                    attempt_num.set(n);
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    let hash = league_ledger::client::transaction_hash(
                        &league_ledger::client::decode_hex(blob).unwrap_or_default(),
                    );
                    outer_hashes.borrow_mut().push(hash);
                    Ok(json!({ "result": { "engine_result": "terQUEUED" } }))
                }
                "tx" => {
                    let q = params["transaction"].as_str().unwrap_or_default();
                    let outers = outer_hashes.borrow();
                    if outers.iter().any(|h| h == q) {
                        return Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 30_001 + u64::from(attempt_num.get()),
                                "meta": { "TransactionResult": "tesSUCCESS" }
                            }
                        }));
                    }
                    // Attempt 1: outer validated tesSUCCESS, inner reverted (txnNotFound!).
                    // Attempt 2: fresh outer ticket succeeded and inner now points to attempt 2's outer hash!
                    if attempt_num.get() == 1 {
                        Ok(json!({ "result": { "error": "txnNotFound" } }))
                    } else {
                        let latest_outer = outers.last().cloned().unwrap_or_default();
                        Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 30_003,
                                "meta": {
                                    "TransactionResult": "tesSUCCESS",
                                    "ParentBatchID": latest_outer
                                }
                            }
                        }))
                    }
                }
                _ => Err(format!("unexpected {method}")),
            }
        }));

        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let mut outer_pool = TicketPool::default();
        outer_pool.replace_tickets(vec![100, 101, 102]);
        let mut inner_pools = BTreeMap::new();
        let mut seat_pool = TicketPool::default();
        seat_pool.replace_tickets(vec![200, 201]);
        inner_pools.insert(seat.address().to_string(), seat_pool);

        let leg1 = payment_iou_json(
            steward.address(),
            seat.address(),
            steward.address(),
            "MKT",
            5_000,
        )
        .unwrap_or_else(|e| panic!("leg1: {e}"));
        let leg2 = payment_iou_json(
            seat.address(),
            steward.address(),
            steward.address(),
            "R00",
            2_000,
        )
        .unwrap_or_else(|e| panic!("leg2: {e}"));

        let submitter = TestnetSubmitter::new(fast_policy());
        let res = submitter
            .submit_batch_reliable(
                &client,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1, leg2],
                    extra_signers: &[&seat],
                    inner_base_drops: None,
                },
                &mut outer_pool,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("batch reliable: {e}"));

        assert_eq!(res.record.attempt, 2);
        assert_eq!(res.record.candidate_outer_hashes.len(), 2);
        // Outer ticket 100 was consumed on attempt 1, inner ticket 101 for steward + 200 for seat were REUSED,
        // and fresh outer ticket 102 landed attempt 2!
        assert_eq!(res.record.outer_ticket_used, Some(102));
        assert_eq!(res.record.inner_tickets_used, vec![101, 200]);
        assert_eq!(res.batch.inners.len(), 2);
        assert_eq!(outer_pool.remaining(), 0);
        assert_eq!(inner_pools[seat.address()].remaining(), 1); // 201 untouched!
    }

    #[test]
    fn regent_delegated_submit_enforces_policy_and_1_25x_fee_and_boot_amendments_work() {
        let seat = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("seat: {e}"));
        let regent = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("reg: {e}"));
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));

        let mut features = serde_json::Map::new();
        for (idx, name) in TESTNET_REQUIRED_AMENDMENTS.iter().enumerate() {
            features.insert(
                format!("{idx:064X}"),
                json!({ "name": name, "enabled": true, "supported": true }),
            );
        }
        let features_val = Value::Object(features);
        let t = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(40_000, "1000-40000")),
                "feature" => Ok(json!({ "result": { "features": features_val.clone() } })),
                "fee" => Ok(json!({
                    "result": {
                        "drops": { "base_fee": "10", "open_ledger_fee": "40", "minimum_fee": "10" },
                        "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                    }
                })),
                "account_info" => Ok(json!({ "result": { "account_data": { "Sequence": 11 } } })),
                "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 40_001,
                        "meta": { "TransactionResult": "tesSUCCESS" }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));

        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let enabled = client
            .verify_boot_amendments()
            .unwrap_or_else(|e| panic!("boot: {e}"));
        assert_eq!(enabled.len(), 8);

        let submitter = TestnetSubmitter::new(fast_policy());
        // Raw XRP payment via Regent is refused before any RPC!
        assert!(matches!(
            submitter.submit_regent_delegated_reliable(
                &client,
                seat.address(),
                &regent,
                json!({
                    "TransactionType": "Payment",
                    "Destination": steward.address(),
                    "Amount": "1000000"
                }),
                None,
            ),
            Err(StewardError::RegentPolicyViolation(_))
        ));

        // Permitted IOU Payment succeeds at >= 1.25x open_ledger_fee (40 * 5/4 = 50 -> scaled 6/5 = 60).
        let receipt = submitter
            .submit_regent_delegated_reliable(
                &client,
                seat.address(),
                &regent,
                json!({
                    "TransactionType": "Payment",
                    "Destination": steward.address(),
                    "Amount": {
                        "currency": "MKT",
                        "issuer": steward.address(),
                        "value": "1"
                    }
                }),
                None,
            )
            .unwrap_or_else(|e| panic!("regent ok: {e}"));
        assert_eq!(receipt.engine_result, "tesSUCCESS");
        assert!(receipt.record.fee_drops >= 50);
    }

    #[test]
    fn tef_past_seq_and_tef_no_ticket_handle_idempotency_and_ticket_refresh() {
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("acct: {e}"));
        let submit_n = Cell::new(0_u32);
        let t =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(50_000, "1000-50000")),
                    "fee" => Ok(live_fee_reply()),
                    "account_objects" => Ok(json!({
                        "result": { "account_objects": [{ "TicketSequence": 88 }] }
                    })),
                    "submit" => {
                        let n = submit_n.get() + 1;
                        submit_n.set(n);
                        match n {
                            1 => Ok(json!({ "result": { "engine_result": "terPRE_TICKET" } })),
                            2 => Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } })),
                            _ => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                        }
                    }
                    "tx" => {
                        if submit_n.get() < 3 {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        } else {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 50_002,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        }
                    }
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let mut pool = TicketPool::default();
        pool.replace_tickets(vec![50]);
        let submitter = TestnetSubmitter::new(fast_policy());
        let receipt = submitter
            .submit_raw_json_reliable(
                &client,
                &acct,
                json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                Some(&mut pool),
                None,
                true,
            )
            .unwrap_or_else(|e| panic!("recover: {e}"));
        assert_eq!(receipt.record.attempt, 3);
        assert_eq!(receipt.record.outer_ticket_used, Some(88));
        assert_eq!(receipt.engine_result, "tesSUCCESS");

        // Permanent tem* error aborts immediately on attempt 1.
        let t_perm = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(50_000, "1000-50000")),
                "fee" => Ok(live_fee_reply()),
                "account_info" => Ok(json!({ "result": { "account_data": { "Sequence": 1 } } })),
                "submit" => Ok(json!({
                    "result": { "engine_result": "telNETWORK_ID_MAKES_TX_NON_CANONICAL" }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client_perm = Testnet::with_transport(t_perm, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client_perm: {e}"));
        let Err(err) = submitter.submit_raw_json_reliable(
            &client_perm,
            &acct,
            json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
            None,
            None,
            true,
        ) else {
            panic!("permanent rejection must abort immediately");
        };
        assert!(
            err.to_string()
                .contains("telNETWORK_ID_MAKES_TX_NON_CANONICAL")
        );
    }

    #[test]
    fn standalone_impl_satisfies_xrpl_rpc_client_and_advances_ledger() {
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("acct: {e}"));
        let t =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": STANDALONE_NETWORK_ID,
                                "validation_quorum": 0,
                                "peers": 0,
                                "server_state": "full",
                                "complete_ledgers": "1-10",
                                "validated_ledger": { "seq": 10 }
                            }
                        }
                    })),
                    "ledger_accept" => Ok(json!({ "result": { "ledger_current_index": 11 } })),
                    "fee" => Ok(live_fee_reply()),
                    "account_info" => {
                        Ok(json!({ "result": { "account_data": { "Sequence": 4 } } }))
                    }
                    "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    "tx" => Ok(json!({
                        "result": {
                            "validated": true,
                            "ledger_index": 11,
                            "meta": { "TransactionResult": "tesSUCCESS" }
                        }
                    })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let client = StandAlone::with_transport("http://127.0.0.1:5005", t)
            .unwrap_or_else(|e| panic!("standalone: {e}"));
        assert_eq!(client.network_id(), STANDALONE_NETWORK_ID);
        assert!(client.is_standalone());
        let submitter = TestnetSubmitter::new(fast_policy());
        let receipt = submitter
            .submit_raw_json_reliable(
                &client,
                &acct,
                json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                None,
                None,
                true,
            )
            .unwrap_or_else(|e| panic!("sa submit: {e}"));
        assert_eq!(receipt.ledger_index, 11);
        assert_eq!(receipt.engine_result, "tesSUCCESS");
    }

    #[test]
    fn raw_and_batch_cover_idempotent_tef_retries_pagination_and_edge_errors() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("seat: {e}"));

        // 1. TicketPool push_front + paginated refresh_ticket_pool_rpc.
        let page_calls = Cell::new(0_u32);
        let t_page = ScriptedTransport(RefCell::new(|_url: &str, method: &str, params: &Value| {
            match method {
                "server_info" => Ok(testnet_info_reply(60_000, "1-60000")),
                "account_objects" => {
                    let n = page_calls.get() + 1;
                    page_calls.set(n);
                    if n == 1 {
                        assert!(params.get("marker").is_none());
                        Ok(json!({
                            "result": {
                                "account_objects": [{ "TicketSequence": 30 }, { "TicketSequence": 10 }],
                                "marker": "page2"
                            }
                        }))
                    } else {
                        assert_eq!(params["marker"], "page2");
                        Ok(json!({
                            "result": {
                                "account_objects": [{ "TicketSequence": 20 }, { "TicketSequence": 10 }]
                            }
                        }))
                    }
                }
                _ => Err(format!("unexpected {method}")),
            }
        }));
        let c_page = Testnet::with_transport(t_page, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_page: {e}"));
        let mut pool = TicketPool::default();
        let count = refresh_ticket_pool_rpc(&c_page, steward.address(), &mut pool)
            .unwrap_or_else(|e| panic!("refresh: {e}"));
        assert_eq!(count, 3);
        assert_eq!(pool.pop(), Some(10));
        pool.push_front(10);
        pool.push_front(10); // deduped
        assert_eq!(pool.pop(), Some(10));

        // 2. Raw tx: tefMAX_LEDGER preliminary retry -> tefALREADY idempotent hit, plus tec* non-required & required.
        let step = Cell::new(0_u32);
        let t_idem = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1-60000"
                        }
                    }
                })),
                "ledger" => Ok(json!({
                    "result": { "ledger": { "ledger_index": "60000" } }
                })),
                "fee" => Ok(live_fee_reply()),
                "account_info" => Ok(json!({ "result": { "account_data": { "Sequence": 9 } } })),
                "submit" => {
                    let s = step.get() + 1;
                    step.set(s);
                    match s {
                        1 => Ok(json!({ "result": { "engine_result": "tefMAX_LEDGER" } })),
                        2 => Ok(json!({ "result": { "engine_result": "tefALREADY" } })),
                        _ => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    }
                }
                "tx" => {
                    if step.get() == 1 {
                        Ok(json!({ "result": { "error": "txnNotFound" } }))
                    } else if step.get() == 2 {
                        Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 60_001,
                                "meta": { "TransactionResult": "tesSUCCESS" }
                            }
                        }))
                    } else {
                        Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 60_002,
                                "meta": { "TransactionResult": "tecNO_TARGET" }
                            }
                        }))
                    }
                }
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_idem = Testnet::with_transport(t_idem, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_idem: {e}"));
        let submitter = TestnetSubmitter::new(fast_policy());
        let ok_idem = submitter
            .submit_raw_json_reliable(
                &c_idem,
                &steward,
                json!({ "TransactionType": "AccountSet", "Account": steward.address() }),
                None,
                None,
                true,
            )
            .unwrap_or_else(|e| panic!("idem: {e}"));
        assert_eq!(ok_idem.record.attempt, 2);
        assert_eq!(ok_idem.engine_result, "tesSUCCESS");

        // tecNO_TARGET returns Ok when require_tes_success == false, Err when true.
        let tec_ok = submitter
            .submit_raw_json_reliable(
                &c_idem,
                &steward,
                json!({ "TransactionType": "EscrowCancel", "Account": steward.address(), "Owner": seat.address(), "OfferSequence": 1 }),
                None,
                None,
                false,
            )
            .unwrap_or_else(|e| panic!("tec ok: {e}"));
        assert_eq!(tec_ok.engine_result, "tecNO_TARGET");
        assert!(
            submitter
                .submit_raw_json_reliable(
                    &c_idem,
                    &steward,
                    json!({ "TransactionType": "EscrowCancel", "Account": steward.address(), "Owner": seat.address(), "OfferSequence": 1 }),
                    None,
                    None,
                    true,
                )
                .is_err()
        );

        // 3. Batch: telCAN_NOT_QUEUE_FEE -> terPRE_TICKET -> tefNO_TICKET refresh -> validated tesSUCCESS!
        let b_step = Cell::new(0_u32);
        let b_outer_hashes = RefCell::new(Vec::<String>::new());
        let t_batch = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(70_000, "1-70000")),
                "fee" => Ok(live_fee_reply()),
                "account_objects" => Ok(json!({
                    "result": {
                        "account_objects": [
                            { "TicketSequence": 401 },
                            { "TicketSequence": 402 },
                            { "TicketSequence": 405 }
                        ]
                    }
                })),
                "submit" => {
                    let s = b_step.get() + 1;
                    b_step.set(s);
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    let hash = league_ledger::client::transaction_hash(
                        &league_ledger::client::decode_hex(blob).unwrap_or_default(),
                    );
                    b_outer_hashes.borrow_mut().push(hash);
                    match s {
                        1 => Ok(json!({ "result": { "engine_result": "telCAN_NOT_QUEUE_FEE" } })),
                        2 => Ok(json!({ "result": { "engine_result": "terPRE_TICKET" } })),
                        3 => Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } })),
                        _ => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    }
                }
                "tx" => {
                    let q = params["transaction"].as_str().unwrap_or_default();
                    let outers = b_outer_hashes.borrow();
                    let latest_outer = outers.last().cloned().unwrap_or_default();
                    if b_step.get() < 4 || (outers.iter().any(|h| h == q) && q != latest_outer) {
                        Ok(json!({ "result": { "error": "txnNotFound" } }))
                    } else {
                        Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 70_001,
                                "meta": {
                                    "TransactionResult": "tesSUCCESS",
                                    "ParentBatchID": latest_outer
                                }
                            }
                        }))
                    }
                }
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_batch = Testnet::with_transport(t_batch, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_batch: {e}"));
        let mut outer_pool = TicketPool::default();
        outer_pool.replace_tickets(vec![400, 401, 402]);
        let mut inner_pools = BTreeMap::new();
        let leg1 = payment_iou_json(
            steward.address(),
            seat.address(),
            steward.address(),
            "MKT",
            1_000,
        )
        .unwrap_or_else(|e| panic!("l1: {e}"));
        let leg2 = payment_iou_json(
            steward.address(),
            seat.address(),
            steward.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("l2: {e}"));
        let batch_res = submitter
            .submit_batch_reliable(
                &c_batch,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut outer_pool,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("batch recover: {e}"));
        assert_eq!(batch_res.record.attempt, 4);
        assert_eq!(batch_res.record.outer_ticket_used, Some(405));

        // 4. Batch expiry with HistoryGap vs permanent temBAD_FEE + outer tec* failure + poll timeout.
        let t_gap =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(80_010, "80005-80010")),
                    "fee" => Ok(live_fee_reply()),
                    "submit" => Ok(json!({ "result": { "engine_result": "temBAD_FEE" } })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let c_gap = Testnet::with_transport(t_gap, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_gap: {e}"));
        let mut op2 = TicketPool::default();
        op2.replace_tickets(vec![500, 501, 502]);
        let Err(err_perm) = submitter.submit_batch_reliable(
            &c_gap,
            BatchSubmitRequest {
                outer_signer: &steward,
                inner_templates: vec![leg1.clone(), leg2.clone()],
                extra_signers: &[],
                inner_base_drops: None,
            },
            &mut op2,
            &mut inner_pools,
        ) else {
            panic!("temBAD_FEE must fail permanently");
        };
        assert!(err_perm.to_string().contains("temBAD_FEE"));

        // Batch poll timeout when ledger never passes LLS.
        let t_timeout = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(80_000, "1-80000")),
                "fee" => Ok(live_fee_reply()),
                "submit" => Ok(json!({ "result": { "engine_result": "terQUEUED" } })),
                "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_timeout = Testnet::with_transport(t_timeout, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_timeout: {e}"));
        let mut op3 = TicketPool::default();
        op3.replace_tickets(vec![600, 601, 602]);
        let short_submitter = TestnetSubmitter::new(SubmitPolicy {
            max_polls_per_attempt: 2,
            poll_interval: Duration::ZERO,
            max_attempts: 1,
            ..SubmitPolicy::default()
        });
        assert!(
            short_submitter
                .submit_batch_reliable(
                    &c_timeout,
                    BatchSubmitRequest {
                        outer_signer: &steward,
                        inner_templates: vec![leg1, leg2],
                        extra_signers: &[],
                        inner_base_drops: None,
                    },
                    &mut op3,
                    &mut inner_pools,
                )
                .is_err()
        );
    }

    #[test]
    fn batch_expiry_gap_outer_tec_idempotent_tef_closing_race_and_standalone_batch() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("seat: {e}"));
        let leg1 = payment_iou_json(
            steward.address(),
            seat.address(),
            steward.address(),
            "MKT",
            1_000,
        )
        .unwrap_or_else(|e| panic!("l1: {e}"));
        let leg2 = payment_iou_json(
            steward.address(),
            seat.address(),
            steward.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("l2: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 3,
            max_attempts: 2,
            ..SubmitPolicy::default()
        });
        let mut inner_pools = BTreeMap::new();

        // 1. Empty outer or inner ticket pools fail cleanly with TicketPoolExhausted.
        let t_dummy = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(100, "1-100")),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_dummy = Testnet::with_transport(t_dummy, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_dummy: {e}"));
        let mut empty_pool = TicketPool::default();
        assert!(matches!(
            submitter.submit_batch_reliable(
                &c_dummy,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut empty_pool,
                &mut inner_pools,
            ),
            Err(StewardError::TicketPoolExhausted(_))
        ));
        let mut one_ticket = TicketPool::default();
        one_ticket.replace_tickets(vec![10]);
        assert!(matches!(
            submitter.submit_batch_reliable(
                &c_dummy,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut one_ticket,
                &mut inner_pools,
            ),
            Err(StewardError::TicketPoolExhausted(_))
        ));

        // 2. Batch expiry retries keeping tickets, then fails tefMAX_LEDGER; also HistoryGap blocks expiry.
        let head = Cell::new(90_000_u64);
        let gap_mode = Cell::new(true);
        let t_exp =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => {
                        let h = head.get();
                        let cl = if gap_mode.get() {
                            format!("90005-{h}")
                        } else {
                            format!("1-{h}")
                        };
                        Ok(testnet_info_reply(h, &cl))
                    }
                    "fee" => Ok(live_fee_reply()),
                    "submit" => {
                        head.set(head.get() + 10);
                        Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                    }
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let c_exp = Testnet::with_transport(t_exp, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_exp: {e}"));
        let mut p_gap = TicketPool::default();
        p_gap.replace_tickets(vec![1, 2, 3]);
        assert!(matches!(
            submitter.submit_batch_reliable(
                &c_exp,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut p_gap,
                &mut inner_pools,
            ),
            Err(StewardError::HistoryGap { .. })
        ));
        gap_mode.set(false);
        head.set(90_000);
        let mut p_exp = TicketPool::default();
        p_exp.replace_tickets(vec![11, 12, 13]);
        let Err(err_exp) = submitter.submit_batch_reliable(
            &c_exp,
            BatchSubmitRequest {
                outer_signer: &steward,
                inner_templates: vec![leg1.clone(), leg2.clone()],
                extra_signers: &[],
                inner_base_drops: None,
            },
            &mut p_exp,
            &mut inner_pools,
        ) else {
            panic!("batch expiry must fail tefMAX_LEDGER");
        };
        assert!(err_exp.to_string().contains("tefMAX_LEDGER"));

        // 3. Batch outer validated with tecUNFUNDED + Batch tefALREADY idempotent recovery + closing-ledger race!
        let mode = Cell::new(0_u8);
        let tx_calls = Cell::new(0_u32);
        let last_hash = RefCell::new(String::new());
        let race_head = Cell::new(91_000_u64);
        let t_multi = ScriptedTransport(RefCell::new(
            |_url: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(race_head.get(), "1-95000")),
                "fee" => Ok(live_fee_reply()),
                "submit" => {
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    let h = league_ledger::client::transaction_hash(
                        &league_ledger::client::decode_hex(blob).unwrap_or_default(),
                    );
                    *last_hash.borrow_mut() = h;
                    match mode.get() {
                        0 => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                        1 => Ok(json!({ "result": { "engine_result": "tefALREADY" } })),
                        _ => {
                            race_head.set(91_010);
                            Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                        }
                    }
                }
                "tx" => {
                    let n = tx_calls.get() + 1;
                    tx_calls.set(n);
                    let outer = last_hash.borrow().clone();
                    match mode.get() {
                        0 => Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 91_001,
                                "meta": { "TransactionResult": "tecUNFUNDED" }
                            }
                        })),
                        1 => Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 91_002,
                                "meta": {
                                    "TransactionResult": "tesSUCCESS",
                                    "ParentBatchID": outer
                                }
                            }
                        })),
                        _ => {
                            // First tx check returns txnNotFound; recheck AFTER validated_seq > LLS finds it!
                            if n == 1 {
                                Ok(json!({ "result": { "error": "txnNotFound" } }))
                            } else {
                                Ok(json!({
                                    "result": {
                                        "validated": true,
                                        "ledger_index": 91_006,
                                        "meta": {
                                            "TransactionResult": "tesSUCCESS",
                                            "ParentBatchID": outer
                                        }
                                    }
                                }))
                            }
                        }
                    }
                }
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_multi = Testnet::with_transport(t_multi, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_multi: {e}"));
        let mut p_tec = TicketPool::default();
        p_tec.replace_tickets(vec![21, 22, 23]);
        assert!(
            submitter
                .submit_batch_reliable(
                    &c_multi,
                    BatchSubmitRequest {
                        outer_signer: &steward,
                        inner_templates: vec![leg1.clone(), leg2.clone()],
                        extra_signers: &[],
                        inner_base_drops: None,
                    },
                    &mut p_tec,
                    &mut inner_pools,
                )
                .is_err()
        );

        mode.set(1);
        let mut p_already = TicketPool::default();
        p_already.replace_tickets(vec![31, 32, 33]);
        let idem_batch = submitter
            .submit_batch_reliable(
                &c_multi,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut p_already,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("idem batch: {e}"));
        assert_eq!(idem_batch.batch.ledger_index, 91_002);

        // Exact closing-ledger race recheck (tx misses first poll, server advances > LLS, recheck succeeds!).
        mode.set(2);
        tx_calls.set(0);
        let mut p_race = TicketPool::default();
        p_race.replace_tickets(vec![41, 42, 43]);
        let race_batch = submitter
            .submit_batch_reliable(
                &c_multi,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1.clone(), leg2.clone()],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut p_race,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("race batch: {e}"));
        assert_eq!(race_batch.batch.ledger_index, 91_006);

        // 4. StandAlone Batch terQUEUED double ledger_accept + verify_boot_amendments!
        let sa_hash = RefCell::new(String::new());
        let mut sa_features = serde_json::Map::new();
        for (idx, name) in league_standalone::MAINNET_MATCHED_AMENDMENTS
            .iter()
            .enumerate()
        {
            sa_features.insert(
                format!("{idx:064X}"),
                json!({ "name": name, "enabled": true, "supported": true }),
            );
        }
        let sa_features_val = Value::Object(sa_features);
        let t_sa = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": STANDALONE_NETWORK_ID,
                            "validation_quorum": 0,
                            "peers": 0,
                            "server_state": "full",
                            "complete_ledgers": "1-20",
                            "validated_ledger": { "seq": 20 }
                        }
                    }
                })),
                "feature" => Ok(json!({ "result": { "features": sa_features_val.clone() } })),
                "ledger_accept" => Ok(json!({ "result": { "ledger_current_index": 21 } })),
                "fee" => Ok(live_fee_reply()),
                "submit" => {
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    *sa_hash.borrow_mut() = league_ledger::client::transaction_hash(
                        &league_ledger::client::decode_hex(blob).unwrap_or_default(),
                    );
                    Ok(json!({ "result": { "engine_result": "terQUEUED" } }))
                }
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 21,
                        "meta": {
                            "TransactionResult": "tesSUCCESS",
                            "ParentBatchID": sa_hash.borrow().clone()
                        }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let c_sa = StandAlone::with_transport("http://127.0.0.1:5005", t_sa)
            .unwrap_or_else(|e| panic!("sa: {e}"));
        assert!(!c_sa.verify_boot_amendments().unwrap_or_default().is_empty());
        let mut p_sa = TicketPool::default();
        p_sa.replace_tickets(vec![51, 52, 53]);
        let sa_batch = submitter
            .submit_batch_reliable(
                &c_sa,
                BatchSubmitRequest {
                    outer_signer: &steward,
                    inner_templates: vec![leg1, leg2],
                    extra_signers: &[],
                    inner_base_drops: Some(&[10, 10]),
                },
                &mut p_sa,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("sa batch: {e}"));
        assert_eq!(sa_batch.batch.ledger_index, 21);
    }

    #[test]
    fn submission_types_serde_roundtrip_and_exhaustion_edges() {
        let policy = SubmitPolicy::default();
        let policy_json =
            serde_json::to_string(&policy).unwrap_or_else(|e| panic!("ser policy: {e}"));
        let policy_rt: SubmitPolicy =
            serde_json::from_str(&policy_json).unwrap_or_else(|e| panic!("de policy: {e}"));
        assert_eq!(policy, policy_rt);

        let states = [
            SubmissionState::Pending {
                preliminary: "terQUEUED".into(),
            },
            SubmissionState::Validated {
                tx_hash: "AA".repeat(32),
                ledger_index: 42,
                engine_result: "tesSUCCESS".into(),
            },
            SubmissionState::ExpiredConfirmed {
                observed_validated_ledger: 50,
            },
            SubmissionState::RejectedPermanent {
                engine_result: "temBAD_FEE".into(),
            },
            SubmissionState::NeedsRetry {
                reason: RetryReason::FeeEscalation {
                    code: "telINSUF_FEE_P".into(),
                },
            },
            SubmissionState::NeedsRetry {
                reason: RetryReason::BatchInnerReverted {
                    outer_hash: "BB".repeat(32),
                },
            },
            SubmissionState::NeedsRetry {
                reason: RetryReason::SequenceOrTicketRefresh {
                    code: "terPRE_TICKET".into(),
                },
            },
            SubmissionState::HistoryGapBlocked {
                start_ledger: 10,
                end_ledger: 16,
                complete_ledgers: "12-20".into(),
            },
        ];
        for state in states {
            let rec = TxSubmissionRecord {
                tx_kind: "Batch".into(),
                account: "rTest".into(),
                candidate_outer_hashes: vec!["AA".repeat(32)],
                reverted_outer_hashes: vec!["CC".repeat(32)],
                inner_hashes: vec!["DD".repeat(32)],
                outer_ticket_used: Some(100),
                inner_tickets_used: vec![101, 102],
                submitted_at_ledger_a: 10,
                last_ledger_seq: 16,
                fee_drops: 120,
                attempt: 2,
                state,
            };
            let s = serde_json::to_string(&rec).unwrap_or_else(|e| panic!("ser rec: {e}"));
            let rt: TxSubmissionRecord =
                serde_json::from_str(&s).unwrap_or_else(|e| panic!("de rec: {e}"));
            assert_eq!(rec, rt);
        }

        // Single-attempt exhaustion paths for telINSUF_FEE_P, terPRE_TICKET, tefMAX_LEDGER, tefNO_TICKET.
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("a: {e}"));
        let one_shot = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 1,
            max_attempts: 1,
            ..SubmitPolicy::default()
        });
        for prelim in [
            "telINSUF_FEE_P",
            "terPRE_TICKET",
            "tefMAX_LEDGER",
            "tefNO_TICKET",
        ] {
            let code = prelim.to_string();
            let t = ScriptedTransport(RefCell::new(
                move |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(100, "1-100")),
                    "fee" => Ok(live_fee_reply()),
                    "account_info" => {
                        Ok(json!({ "result": { "account_data": { "Sequence": 1 } } }))
                    }
                    "submit" => Ok(json!({ "result": { "engine_result": code.clone() } })),
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
            let c = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
                .unwrap_or_else(|e| panic!("c: {e}"));
            assert!(
                one_shot
                    .submit_raw_json_reliable(
                        &c,
                        &acct,
                        json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                        None,
                        None,
                        true,
                    )
                    .is_err()
            );
        }

        // Batch single-attempt exhaustion for telCAN_NOT_QUEUE_FEE, terPRE_SEQ, tefNO_TICKET, and inner revert.
        let seat = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("seat: {e}"));
        let leg1 = payment_iou_json(acct.address(), seat.address(), acct.address(), "MKT", 100)
            .unwrap_or_else(|e| panic!("l1: {e}"));
        let leg2 = payment_iou_json(acct.address(), seat.address(), acct.address(), "R00", 100)
            .unwrap_or_else(|e| panic!("l2: {e}"));
        let mut inner_pools = BTreeMap::new();
        for prelim in ["telCAN_NOT_QUEUE_FEE", "terPRE_SEQ", "tefNO_TICKET"] {
            let code = prelim.to_string();
            let t = ScriptedTransport(RefCell::new(
                move |_url: &str, method: &str, _params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(100, "1-100")),
                    "fee" => Ok(live_fee_reply()),
                    "submit" => Ok(json!({ "result": { "engine_result": code.clone() } })),
                    "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
            let c = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
                .unwrap_or_else(|e| panic!("c: {e}"));
            let mut op = TicketPool::default();
            op.replace_tickets(vec![1, 2, 3]);
            assert!(
                one_shot
                    .submit_batch_reliable(
                        &c,
                        BatchSubmitRequest {
                            outer_signer: &acct,
                            inner_templates: vec![leg1.clone(), leg2.clone()],
                            extra_signers: &[],
                            inner_base_drops: None,
                        },
                        &mut op,
                        &mut inner_pools,
                    )
                    .is_err()
            );
        }

        // Inner revert on final attempt returns BatchInnerFailed directly.
        let t_rev =
            ScriptedTransport(RefCell::new(
                |_url: &str, method: &str, params: &Value| match method {
                    "server_info" => Ok(testnet_info_reply(100, "1-100")),
                    "fee" => Ok(live_fee_reply()),
                    "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    "tx" => {
                        let q = params["transaction"].as_str().unwrap_or_default();
                        if q.len() == 64 {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 101,
                                    "meta": {
                                        "TransactionResult": "tesSUCCESS",
                                        "ParentBatchID": "00".repeat(32)
                                    }
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "error": "txnNotFound" } }))
                        }
                    }
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let c_rev = Testnet::with_transport(t_rev, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("c_rev: {e}"));
        let mut op_rev = TicketPool::default();
        op_rev.replace_tickets(vec![10, 11, 12]);
        assert!(matches!(
            one_shot.submit_batch_reliable(
                &c_rev,
                BatchSubmitRequest {
                    outer_signer: &acct,
                    inner_templates: vec![leg1, leg2],
                    extra_signers: &[],
                    inner_base_drops: None,
                },
                &mut op_rev,
                &mut inner_pools,
            ),
            Err(StewardError::BatchInnerFailed { .. })
        ));
    }

    #[test]
    fn batch_tef_no_ticket_refreshes_stale_inner_tickets_and_fixed_single_never_pulls_pool() {
        let outer = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("outer: {e}"));
        let extra = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("extra: {e}"));
        let fast = SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            max_attempts: 3,
            ..SubmitPolicy::default()
        };
        let submitter = TestnetSubmitter::new(fast);

        // 1. Stale inner ticket on `extra` signer in `inner_ticket_pools`: outer `10` and `11`
        // stay valid, while extra's stale `20` is replaced by unused `21` (`22` stays queued).
        let step = Cell::new(0_u32);
        let outer_addr = outer.address().to_owned();
        let extra_addr = extra.address().to_owned();
        let last_outer_hash = RefCell::new(String::new());
        let leg1 = payment_iou_json(&outer_addr, &extra_addr, &outer_addr, "MKT", 500)
            .unwrap_or_else(|e| panic!("leg1: {e}"));
        let leg2 = payment_iou_json(&extra_addr, &outer_addr, &outer_addr, "R00", 500)
            .unwrap_or_else(|e| panic!("leg2: {e}"));

        let t_inner = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(90_000, "1-90000")),
                "fee" => Ok(live_fee_reply()),
                "account_objects" => {
                    let acct = params["account"].as_str().unwrap_or_default();
                    if acct == outer_addr {
                        Ok(json!({
                            "result": {
                                "account_objects": [
                                    { "TicketSequence": 10 },
                                    { "TicketSequence": 11 }
                                ]
                            }
                        }))
                    } else if acct == extra_addr {
                        Ok(json!({
                            "result": {
                                "account_objects": [
                                    { "TicketSequence": 21 },
                                    { "TicketSequence": 22 }
                                ]
                            }
                        }))
                    } else {
                        Err(format!("unexpected account_objects account {acct}"))
                    }
                }
                "submit" => {
                    let n = step.get() + 1;
                    step.set(n);
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    let hash = league_ledger::client::transaction_hash(
                        &league_ledger::client::decode_hex(blob).unwrap_or_default(),
                    );
                    *last_outer_hash.borrow_mut() = hash;
                    if n == 1 {
                        Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } }))
                    } else {
                        Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                    }
                }
                "tx" => {
                    if step.get() < 2 {
                        Ok(json!({ "result": { "error": "txnNotFound" } }))
                    } else {
                        let oh = last_outer_hash.borrow().clone();
                        Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 90_001,
                                "meta": {
                                    "TransactionResult": "tesSUCCESS",
                                    "ParentBatchID": oh
                                }
                            }
                        }))
                    }
                }
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client = Testnet::with_transport(t_inner, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let mut outer_pool = TicketPool::default();
        outer_pool.replace_tickets(vec![10, 11]);
        let mut inner_pools = BTreeMap::new();
        let mut extra_pool = TicketPool::default();
        extra_pool.replace_tickets(vec![20, 21]);
        inner_pools.insert(extra.address().to_owned(), extra_pool);

        let batch_receipt = submitter
            .submit_batch_reliable(
                &client,
                BatchSubmitRequest {
                    outer_signer: &outer,
                    inner_templates: vec![leg1, leg2],
                    extra_signers: &[&extra],
                    inner_base_drops: None,
                },
                &mut outer_pool,
                &mut inner_pools,
            )
            .unwrap_or_else(|e| panic!("inner ticket refresh: {e}"));
        assert_eq!(batch_receipt.record.attempt, 2);
        assert_eq!(batch_receipt.record.outer_ticket_used, Some(10));
        assert_eq!(batch_receipt.record.inner_tickets_used, vec![11, 21]);
        assert!(inner_pools[extra.address()].contains(22));
        assert_eq!(inner_pools[extra.address()].remaining(), 1);

        // 2. FixedSingle ticket caller encountering tefNO_TICKET never calls `account_objects`
        // to pull a fresh pool ticket and never falls back to Sequence.
        let saw_account_objects = std::rc::Rc::new(Cell::new(false));
        let saw_account_objects_cb = std::rc::Rc::clone(&saw_account_objects);
        let submit_calls = std::rc::Rc::new(Cell::new(0_u32));
        let submit_calls_cb = std::rc::Rc::clone(&submit_calls);
        let t_fixed = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(91_000, "1-91000")),
                "fee" => Ok(live_fee_reply()),
                "account_objects" => {
                    saw_account_objects_cb.set(true);
                    Ok(json!({ "result": { "account_objects": [{ "TicketSequence": 999 }] } }))
                }
                "submit" => {
                    submit_calls_cb.set(submit_calls_cb.get() + 1);
                    Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } }))
                }
                "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client_fixed = Testnet::with_transport(t_fixed, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client_fixed: {e}"));
        let err = submitter
            .submit_raw_json_reliable_with_selection(
                &client_fixed,
                RawTxSubmitSpec {
                    signer: &outer,
                    tx_template: json!({ "TransactionType": "AccountSet", "Account": outer.address() }),
                    base_drops_override: None,
                    require_tes_success: true,
                    seed: None,
                },
                TicketSelection::FixedSingle(77),
            )
            .err()
            .unwrap_or_else(|| panic!("FixedSingle tefNO_TICKET must fail closed"));
        assert!(err.to_string().contains("tefNO_TICKET"), "{err}");
        assert!(!saw_account_objects.get());
        assert_eq!(submit_calls.get(), 1);
    }

    #[test]
    fn tef_no_ticket_errors_on_empty_pool_refresh_and_rejects_seeded_none_selection() {
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("acct: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            max_attempts: 3,
            max_polls_per_attempt: 1,
            poll_interval: Duration::ZERO,
            ..SubmitPolicy::default()
        });

        // 1. TicketSelection::Pool refreshes to empty pool on tefNO_TICKET -> TicketPoolExhausted.
        let t_pool = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(92_000, "1-92000")),
                "fee" => Ok(live_fee_reply()),
                "account_objects" => Ok(json!({ "result": { "account_objects": [] } })),
                "submit" => Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } })),
                "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client_pool = Testnet::with_transport(t_pool, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client_pool: {e}"));
        let mut pool = TicketPool::default();
        pool.replace_tickets(vec![55]);
        let err = submitter
            .submit_raw_json_reliable(
                &client_pool,
                &acct,
                json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                Some(&mut pool),
                None,
                true,
            )
            .err()
            .unwrap_or_else(|| panic!("empty pool after tefNO_TICKET must fail"));
        assert!(matches!(err, StewardError::TicketPoolExhausted(_)), "{err}");

        // 2. TicketSelection::None carrying a seeded TicketSequence treats tefNO_TICKET as permanent.
        let submit_calls = std::rc::Rc::new(Cell::new(0_u32));
        let submit_calls_cb = std::rc::Rc::clone(&submit_calls);
        let t_none = ScriptedTransport(RefCell::new(
            move |_url: &str, method: &str, _params: &Value| match method {
                "server_info" => Ok(testnet_info_reply(92_000, "1-92000")),
                "fee" => Ok(live_fee_reply()),
                "submit" => {
                    submit_calls_cb.set(submit_calls_cb.get() + 1);
                    Ok(json!({ "result": { "engine_result": "tefNO_TICKET" } }))
                }
                "tx" => Ok(json!({ "result": { "error": "txnNotFound" } })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client_none = Testnet::with_transport(t_none, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client_none: {e}"));
        let err = submitter
            .submit_raw_json_reliable_with_selection(
                &client_none,
                RawTxSubmitSpec {
                    signer: &acct,
                    tx_template: json!({ "TransactionType": "AccountSet", "Account": acct.address() }),
                    base_drops_override: None,
                    require_tes_success: true,
                    seed: Some(RawTxRetrySeed {
                        candidate_hashes: Vec::new(),
                        seq_or_ticket: Some(SeqOrTicket::Ticket(88)),
                        submitted_at_ledger_a: 0,
                        last_ledger_seq: 0,
                        last_fee_drops: None,
                        confirmed_expired: true,
                    }),
                },
                TicketSelection::None,
            )
            .err()
            .unwrap_or_else(|| panic!("seeded tefNO_TICKET must not retry"));
        assert!(err.to_string().contains("tefNO_TICKET"), "{err}");
        assert_eq!(submit_calls.get(), 1);
    }
}
