//! Unified [`StewardLedgerClient`] trait, [`TestnetLedgerClient`] production XRPL Testnet
//! adapter, and Master Treasury faucet pre-warming helpers (Phase 4a live Testnet bridge).
//!
//! Bridges [`crate::GameTableSteward`], [`crate::phoenix::rehydrate_three_wave_phoenix`], and
//! [`crate::StewardTableCoordinator`] seamlessly across both local stand-alone `xrpld`
//! (`network_id == 21337`) and live public XRPL Testnet (`network_id == 1`) with zero Phase 1–3
//! regressions.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use league_ledger::client::{LedgerError, Testnet, Transport, complete_ledgers_covers};
use league_ledger::{TESTNET_FAUCET, TESTNET_NETWORK_ID, escrow_finish_base_drops_for_fulfillment};
use league_standalone::client::{StandAlone, StandAloneAccount, StandAloneError, TrustLineBalance};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cleanup::compute_sweepable_xrp_drops;
use crate::codec::{
    BatchEnvelopeParams, FeeSnapshot, SeqOrTicket, TicketPool, VerifiedBatchInner,
    VerifiedBatchResult, batch_base_fee_drops, compute_scaled_fee_drops,
    prepare_batch_all_or_nothing_for_network, prepare_raw_json_tx_for_network,
    regent_delegated_fee_drops, submit_batch_all_or_nothing_standalone,
    submit_raw_json_tx_standalone, validate_regent_delegated_tx,
};
use crate::error::StewardError;
use crate::reserve::{DEFAULT_BASE_RESERVE_DROPS, DEFAULT_OWNER_RESERVE_DROPS, DROPS_PER_XRP};
use crate::testnet_submit::{
    BatchRetrySeed, BatchSubmitRequest, RawTxRetrySeed, RawTxSubmitSpec, SubmitPolicy,
    TestnetSubmitter, TicketSelection, XrplRpcClient,
};

/// Default target Master Treasury balance in drops for live Testnet qualification (`400 XRP`).
pub const DEFAULT_TARGET_TREASURY_DROPS: u64 = 400 * DROPS_PER_XRP;

/// Default bootstrap & Phoenix XRP funding for a Steward Authority account on live Testnet (`50 XRP`).
pub const DEFAULT_TESTNET_STEWARD_FUNDING_DROPS: u64 = 50 * DROPS_PER_XRP;

/// Default bootstrap & Phoenix XRP funding for each Seat account on live Testnet (`20 XRP`).
pub const DEFAULT_TESTNET_SEAT_FUNDING_DROPS: u64 = 20 * DROPS_PER_XRP;

/// Default bootstrap & Phoenix XRP funding for each Standing Regent account on live Testnet (`5 XRP`).
pub const DEFAULT_TESTNET_REGENT_FUNDING_DROPS: u64 = 5 * DROPS_PER_XRP;

/// Stand-alone bootstrap funding per account (`500 XRP`, matching Phase 1–3 defaults).
pub const STANDALONE_BOOTSTRAP_FUNDING_DROPS: u64 = 500 * DROPS_PER_XRP;

/// Stand-alone Phoenix funding per account (`5,000 XRP`, matching Phase 1–3 defaults).
pub const STANDALONE_PHOENIX_FUNDING_DROPS: u64 = 5_000 * DROPS_PER_XRP;

/// Maximum concurrent transactions per account submitted in one open-ledger wave chunk on live
/// Testnet (kept below rippled's 10-tx per-account `TxQ` cap).
const MAX_WAVE_CHUNK_SIZE: usize = 8;

/// Maximum total transactions packed across distinct accounts in one open-ledger wave chunk.
const MAX_WAVE_TOTAL_ITEMS: usize = 24;

fn next_wave_chunk_end(accounts: &[&str], offset: usize) -> usize {
    let mut per_account = BTreeMap::<&str, usize>::new();
    let mut end = offset;
    while end < accounts.len() && end - offset < MAX_WAVE_TOTAL_ITEMS {
        let acct = accounts[end];
        let count = per_account.entry(acct).or_insert(0);
        if *count >= MAX_WAVE_CHUNK_SIZE {
            break;
        }
        *count += 1;
        end += 1;
    }
    end.max((offset + 1).min(accounts.len()))
}

/// Role of an XRPL account funded during table bootstrap or 3-wave Phoenix rehydration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StewardAccountRole {
    /// Table Authority / Steward issuer account.
    Steward,
    /// Seated player account.
    Seat,
    /// Standing Regent delegate account.
    Regent,
}

/// Configurable per-role XRP funding drops and close-time polling parameters for
/// [`TestnetLedgerClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestnetFundingConfig {
    /// Bootstrap funding for Steward Authority account in drops (`50 XRP` default).
    pub steward_drops: u64,
    /// Bootstrap funding for each Seat account in drops (`20 XRP` default).
    pub seat_drops: u64,
    /// Bootstrap funding for each Standing Regent account in drops (`5 XRP` default).
    pub regent_drops: u64,
    /// Phoenix rehydration funding for Steward Authority account in drops (`50 XRP` default).
    pub phoenix_steward_drops: u64,
    /// Phoenix rehydration funding for each Seat account in drops (`20 XRP` default).
    pub phoenix_seat_drops: u64,
    /// Phoenix rehydration funding for each Standing Regent account in drops (`5 XRP` default).
    pub phoenix_regent_drops: u64,
    /// Polling delay between `ledger` RPC queries inside `wait_until_close_time`.
    pub close_time_poll_interval: Duration,
    /// Maximum `ledger` RPC polls inside `wait_until_close_time` before timing out.
    pub close_time_max_polls: u32,
}

impl Default for TestnetFundingConfig {
    fn default() -> Self {
        Self {
            steward_drops: DEFAULT_TESTNET_STEWARD_FUNDING_DROPS,
            seat_drops: DEFAULT_TESTNET_SEAT_FUNDING_DROPS,
            regent_drops: DEFAULT_TESTNET_REGENT_FUNDING_DROPS,
            phoenix_steward_drops: DEFAULT_TESTNET_STEWARD_FUNDING_DROPS,
            phoenix_seat_drops: DEFAULT_TESTNET_SEAT_FUNDING_DROPS,
            phoenix_regent_drops: DEFAULT_TESTNET_REGENT_FUNDING_DROPS,
            close_time_poll_interval: Duration::from_secs(1),
            close_time_max_polls: 180,
        }
    }
}

/// Single transaction entry submitted inside [`StewardLedgerClient::submit_raw_tx_wave`].
pub struct WaveTxItem<'a> {
    /// Signing account (`Account` or `Delegate` signer).
    pub signer: &'a StandAloneAccount,
    /// Unsigned XRPL JSON transaction template.
    pub tx_json: Value,
    /// Optional minimum fee floor in drops (e.g. DER-sized `EscrowFinish` floor).
    pub fee_floor_drops: Option<u64>,
    /// Optional pre-allocated `TicketSequence` (`Sequence: 0`).
    pub ticket_sequence: Option<u32>,
    /// Whether validation must report `meta.TransactionResult == "tesSUCCESS"`.
    pub require_tes_success: bool,
}

/// Single `BatchV1_1` (`tfAllOrNothing`) entry submitted inside [`StewardLedgerClient::submit_batch_wave`].
pub struct WaveBatchItem<'a> {
    /// Outer `Batch` submitting/signing account.
    pub outer_signer: &'a StandAloneAccount,
    /// `2..=8` unsigned inner transaction JSON templates.
    pub inner_templates: Vec<Value>,
    /// Extra `BatchSigners` for inner accounts distinct from `outer_signer`.
    pub extra_signers: Vec<&'a StandAloneAccount>,
}

/// Minimal ledger abstraction required by [`crate::GameTableSteward`],
/// [`crate::phoenix::rehydrate_three_wave_phoenix`], and [`crate::StewardTableCoordinator`],
/// implemented identically for [`StandAlone`] (`network_id == 21337`) and
/// [`TestnetLedgerClient`] (`network_id == 1`).
pub trait StewardLedgerClient: XrplRpcClient {
    /// Return `(validated_ledger_index, close_time_ripple)` in XRPL Ripple-epoch seconds.
    fn validated_close_time(&self) -> Result<(u64, u64), StewardError>;

    /// Wait until the validated ledger's `close_time` reaches `target_ripple_close`.
    ///
    /// Calls `ledger_accept` in stand-alone mode; polls `validated_close_time` with bounded
    /// timeout on live Testnet (never calling `ledger_accept` on consensus Testnet).
    fn wait_until_close_time(&self, target_ripple_close: u64) -> Result<(u64, u64), StewardError>;

    /// Fetch paginated validated trust lines for `address`.
    fn account_lines(&self, address: &str) -> Result<Vec<TrustLineBalance>, StewardError>;

    /// Fetch current open-ledger `Sequence` for `address`.
    fn account_sequence(&self, address: &str) -> Result<u32, StewardError>;

    /// Fetch current base transaction fee in drops.
    fn fee_drops(&self) -> Result<u64, StewardError>;

    /// Default XRP drops funded per newly provisioned account of `role` during bootstrap.
    fn bootstrap_funding_drops(&self, role: StewardAccountRole) -> u64;

    /// Default XRP drops funded per account of `role` during 3-wave Phoenix rehydration.
    fn phoenix_funding_drops(&self, role: StewardAccountRole) -> u64;

    /// Funding source account used by Wave-1 Phoenix (`genesis` on stand-alone, Master Treasury
    /// on Testnet).
    fn funding_source_account(&self) -> Result<StandAloneAccount, StewardError>;

    /// Generate a fresh `ed25519` account and fund it with `drops` XRP; returns `(account, tx_hash)`.
    fn fund_new_account(&self, drops: u64) -> Result<(StandAloneAccount, String), StewardError>;

    /// Fund an existing `dest_address` with `drops` XRP; returns `tx_hash`.
    fn fund_existing_account(&self, dest_address: &str, drops: u64)
    -> Result<String, StewardError>;

    /// Sign, submit, and confirm a raw JSON transaction.
    fn submit_raw_signed_tx(
        &self,
        signer: &StandAloneAccount,
        tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError>;

    /// Sign, submit, and confirm a standalone Standing Regent delegated transaction.
    fn submit_regent_delegated_tx(
        &self,
        seat_address: &str,
        regent: &StandAloneAccount,
        tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError>;

    /// Submit an atomic `BatchV1_1` (`tfAllOrNothing`) envelope over `2..=8` inner legs and
    /// verify both outer and every inner transaction (`ParentBatchID` + `tesSUCCESS`).
    fn submit_batch_all_or_nothing(
        &self,
        outer_signer: &StandAloneAccount,
        inner_templates: Vec<Value>,
        extra_signers: &[&StandAloneAccount],
        outer_ticket: Option<u32>,
        outer_ticket_pool: Option<&mut TicketPool>,
        inner_ticket_pools: Option<&mut BTreeMap<String, TicketPool>>,
    ) -> Result<VerifiedBatchResult, StewardError>;

    /// Submit a wave of independent raw transactions concurrently (pipelined into the same open
    /// ledger on Testnet; sequential on stand-alone) and return validated `(tx_hash, reply)` pairs.
    fn submit_raw_tx_wave(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Result<Vec<(String, Value)>, StewardError>;

    /// Submit a wave of independent raw transactions concurrently and return per-item results
    /// in input order so validated sibling completions are preserved if another item fails.
    fn submit_raw_tx_wave_progress(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Vec<Result<(String, Value), StewardError>>;

    /// Submit a wave of independent ticketed `BatchV1_1` envelopes in bounded chunks (`<= 8` per
    /// chunk on Testnet) and return verified batch results in input order.
    fn submit_batch_wave(
        &self,
        items: Vec<WaveBatchItem<'_>>,
        outer_ticket_pool: &mut TicketPool,
        inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
    ) -> Result<Vec<VerifiedBatchResult>, StewardError>;
}

impl<T: Transport> StewardLedgerClient for StandAlone<T> {
    fn validated_close_time(&self) -> Result<(u64, u64), StewardError> {
        StandAlone::validated_close_time(self).map_err(StewardError::StandAlone)
    }

    fn wait_until_close_time(&self, target_ripple_close: u64) -> Result<(u64, u64), StewardError> {
        let (mut seq, mut close_time) = StandAlone::validated_close_time(self)?;
        for _ in 0..500 {
            if close_time >= target_ripple_close {
                return Ok((seq, close_time));
            }
            let _ = self.ledger_accept()?;
            (seq, close_time) = StandAlone::validated_close_time(self)?;
        }
        Err(StewardError::Protocol(format!(
            "stand-alone close_time {close_time} did not reach target {target_ripple_close}"
        )))
    }

    fn account_lines(&self, address: &str) -> Result<Vec<TrustLineBalance>, StewardError> {
        StandAlone::account_lines(self, address).map_err(StewardError::StandAlone)
    }

    fn account_sequence(&self, address: &str) -> Result<u32, StewardError> {
        StandAlone::account_sequence(self, address).map_err(StewardError::StandAlone)
    }

    fn fee_drops(&self) -> Result<u64, StewardError> {
        StandAlone::fee_drops(self).map_err(StewardError::StandAlone)
    }

    fn bootstrap_funding_drops(&self, _role: StewardAccountRole) -> u64 {
        STANDALONE_BOOTSTRAP_FUNDING_DROPS
    }

    fn phoenix_funding_drops(&self, _role: StewardAccountRole) -> u64 {
        STANDALONE_PHOENIX_FUNDING_DROPS
    }

    fn funding_source_account(&self) -> Result<StandAloneAccount, StewardError> {
        StandAloneAccount::genesis().map_err(StewardError::StandAlone)
    }

    fn fund_new_account(&self, drops: u64) -> Result<(StandAloneAccount, String), StewardError> {
        let (acc, receipt) = StandAlone::fund_new_account(self, drops)?;
        Ok((acc, receipt.hash))
    }

    fn fund_existing_account(
        &self,
        dest_address: &str,
        drops: u64,
    ) -> Result<String, StewardError> {
        let receipt = StandAlone::fund_account(self, dest_address, drops)?;
        Ok(receipt.hash)
    }

    fn submit_raw_signed_tx(
        &self,
        signer: &StandAloneAccount,
        tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError> {
        let tx_type = tx_json
            .get("TransactionType")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let fee_str = fee_floor_drops.map(|floor| {
            crate::codec::open_ledger_unit_fee_drops(self, floor)
                .max(floor)
                .to_string()
        });
        let (hash, reply) = submit_raw_json_tx_standalone(
            self,
            signer,
            tx_json,
            fee_str.as_deref(),
            ticket_sequence,
        )?;
        if require_tes_success {
            ensure_reply_tes_success(&tx_type, &reply)?;
        }
        Ok((hash, reply))
    }

    fn submit_regent_delegated_tx(
        &self,
        seat_address: &str,
        regent: &StandAloneAccount,
        mut tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError> {
        let obj = tx_json
            .as_object_mut()
            .ok_or_else(|| StewardError::Protocol("delegated tx must be JSON object".into()))?;
        obj.insert(
            "Account".to_string(),
            Value::String(seat_address.to_string()),
        );
        obj.insert(
            "Delegate".to_string(),
            Value::String(regent.address().to_string()),
        );
        self.submit_raw_signed_tx(
            regent,
            tx_json,
            fee_floor_drops,
            ticket_sequence,
            require_tes_success,
        )
    }

    fn submit_batch_all_or_nothing(
        &self,
        outer_signer: &StandAloneAccount,
        inner_templates: Vec<Value>,
        extra_signers: &[&StandAloneAccount],
        outer_ticket: Option<u32>,
        _outer_ticket_pool: Option<&mut TicketPool>,
        _inner_ticket_pools: Option<&mut BTreeMap<String, TicketPool>>,
    ) -> Result<VerifiedBatchResult, StewardError> {
        submit_batch_all_or_nothing_standalone(
            self,
            outer_signer,
            inner_templates,
            extra_signers,
            outer_ticket,
        )
    }

    fn submit_raw_tx_wave(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Result<Vec<(String, Value)>, StewardError> {
        self.submit_raw_tx_wave_progress(items)
            .into_iter()
            .collect()
    }

    fn submit_raw_tx_wave_progress(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Vec<Result<(String, Value), StewardError>> {
        items
            .into_iter()
            .map(|item| {
                self.submit_raw_signed_tx(
                    item.signer,
                    item.tx_json,
                    item.fee_floor_drops,
                    item.ticket_sequence,
                    item.require_tes_success,
                )
            })
            .collect()
    }

    fn submit_batch_wave(
        &self,
        items: Vec<WaveBatchItem<'_>>,
        outer_ticket_pool: &mut TicketPool,
        inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
    ) -> Result<Vec<VerifiedBatchResult>, StewardError> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let outer_ticket =
                if let Some(pool) = inner_ticket_pools.get_mut(item.outer_signer.address()) {
                    pool.pop()
                } else {
                    outer_ticket_pool.pop()
                };
            out.push(submit_batch_all_or_nothing_standalone(
                self,
                item.outer_signer,
                item.inner_templates,
                &item.extra_signers,
                outer_ticket,
            )?);
        }
        Ok(out)
    }
}

/// Production public XRPL Testnet (`network_id == 1`) adapter implementing [`StewardLedgerClient`]
/// over a checked failover [`Testnet`] client, a pre-warmed Master Treasury account, and
/// [`TestnetSubmitter`].
pub struct TestnetLedgerClient<'a, T: Transport> {
    testnet: &'a Testnet<T>,
    treasury: StandAloneAccount,
    submitter: TestnetSubmitter,
    funding: TestnetFundingConfig,
}

impl<T: Transport> fmt::Debug for TestnetLedgerClient<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestnetLedgerClient")
            .field("active_rpc", &self.testnet.active_rpc_url())
            .field("treasury_address", &self.treasury.address())
            .field("policy", &self.submitter.policy)
            .field("funding", &self.funding)
            .finish()
    }
}

impl<'a, T: Transport> TestnetLedgerClient<'a, T> {
    /// Construct a [`TestnetLedgerClient`] using default [`SubmitPolicy`] and
    /// [`TestnetFundingConfig`].
    #[must_use]
    pub fn new(testnet: &'a Testnet<T>, treasury: StandAloneAccount) -> Self {
        Self::with_config(
            testnet,
            treasury,
            SubmitPolicy::default(),
            TestnetFundingConfig::default(),
        )
    }

    /// Construct a [`TestnetLedgerClient`] with explicit [`SubmitPolicy`] and
    /// [`TestnetFundingConfig`].
    #[must_use]
    pub fn with_config(
        testnet: &'a Testnet<T>,
        treasury: StandAloneAccount,
        policy: SubmitPolicy,
        funding: TestnetFundingConfig,
    ) -> Self {
        Self {
            testnet,
            treasury,
            submitter: TestnetSubmitter::new(policy),
            funding,
        }
    }

    /// Borrow the underlying failover [`Testnet`] client.
    #[must_use]
    pub const fn testnet(&self) -> &'a Testnet<T> {
        self.testnet
    }

    /// Borrow the pre-warmed Master Treasury account.
    #[must_use]
    pub const fn treasury(&self) -> &StandAloneAccount {
        &self.treasury
    }

    /// Classic `r...` address of the Master Treasury account.
    #[must_use]
    pub fn treasury_address(&self) -> &str {
        self.treasury.address()
    }

    /// Borrow the active [`TestnetSubmitter`].
    #[must_use]
    pub const fn submitter(&self) -> &TestnetSubmitter {
        &self.submitter
    }

    /// Active [`TestnetFundingConfig`].
    #[must_use]
    pub const fn funding_config(&self) -> TestnetFundingConfig {
        self.funding
    }

    /// Query the Master Treasury's current validated XRP balance in drops.
    pub fn treasury_balance_drops(&self) -> Result<u64, StewardError> {
        query_account_xrp_drops(self, self.treasury.address())
    }

    fn effective_fee_floor(&self, tx_json: &Value, fee_floor_drops: Option<u64>) -> Option<u64> {
        let base_fee = self.fee_drops().unwrap_or(10).max(10);
        let der_floor = tx_json
            .get("TransactionType")
            .and_then(Value::as_str)
            .filter(|&ty| ty == "EscrowFinish")
            .and_then(|_| tx_json.get("Fulfillment").and_then(Value::as_str))
            .map(|hex_str| {
                escrow_finish_base_drops_for_fulfillment((hex_str.len() / 2) as u64, base_fee)
            });
        match (fee_floor_drops, der_floor) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn submit_sequence_batch_reliable(
        &self,
        outer_signer: &StandAloneAccount,
        inner_templates: Vec<Value>,
        extra_signers: &[&StandAloneAccount],
        outer_ticket: Option<u32>,
    ) -> Result<VerifiedBatchResult, StewardError> {
        let policy = self.submitter.policy;
        let max_attempts = policy.max_attempts.max(1);
        let mut prev_fee_drops: Option<u64> = None;
        let mut candidate_outer_hashes: Vec<String> = Vec::new();
        let mut reverted_outer_hashes: Vec<String> = Vec::new();

        for attempt in 1..=max_attempts {
            let (validated_a, _) = query_validated_head_and_complete(self)?;
            let lls = u32::try_from(validated_a.saturating_add(u64::from(policy.lls_offset)))
                .map_err(|_| StewardError::Protocol("Batch LastLedgerSequence overflow".into()))?;
            let fee_snap = query_fee_snapshot_rpc(self);

            let outer_seq_or_ticket = match outer_ticket {
                Some(t) => SeqOrTicket::Ticket(t),
                None => SeqOrTicket::Sequence(self.account_sequence(outer_signer.address())?),
            };
            let mut next_outer_acct_seq = match outer_seq_or_ticket {
                SeqOrTicket::Ticket(_) => self.account_sequence(outer_signer.address())?,
                SeqOrTicket::Sequence(s) => s.saturating_add(1),
            };
            let mut per_acct_seq = BTreeMap::<String, u32>::new();
            let mut inner_seq_specs = Vec::with_capacity(inner_templates.len());
            for inner in &inner_templates {
                let acct = inner
                    .get("Account")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("inner Batch tx missing Account".into()))?
                    .to_string();
                let spec =
                    if let Some(t) = inner.get("TicketSequence").and_then(Value::as_u64) {
                        SeqOrTicket::Ticket(u32::try_from(t).map_err(|_| {
                            StewardError::Protocol("TicketSequence overflow".into())
                        })?)
                    } else if acct == outer_signer.address() {
                        let s = next_outer_acct_seq;
                        next_outer_acct_seq = next_outer_acct_seq.saturating_add(1);
                        SeqOrTicket::Sequence(s)
                    } else {
                        let next = match per_acct_seq.get(&acct).copied() {
                            Some(s) => s,
                            None => self.account_sequence(&acct)?,
                        };
                        per_acct_seq.insert(acct, next.saturating_add(1));
                        SeqOrTicket::Sequence(next)
                    };
                inner_seq_specs.push(spec);
            }

            let inner_costs = vec![fee_snap.base_fee_drops; inner_templates.len()];
            let extra_signer_count = count_distinct_extra(outer_signer.address(), &inner_templates);
            let batch_base =
                batch_base_fee_drops(extra_signer_count, &inner_costs, fee_snap.base_fee_drops);
            let computed = compute_scaled_fee_drops(
                batch_base,
                &fee_snap,
                policy.fee_safety_num,
                policy.fee_safety_den,
            );
            let fee_drops = match prev_fee_drops {
                Some(prev) => {
                    let cap = batch_base.max(10).saturating_mul(50);
                    let bumped = u64::try_from(
                        (u128::from(prev) * u128::from(policy.retry_fee_bump_num.max(1)))
                            .div_ceil(u128::from(policy.retry_fee_bump_den.max(1))),
                    )
                    .unwrap_or(cap);
                    computed.max(bumped.max(prev.saturating_add(1))).min(cap)
                }
                None => computed,
            };
            prev_fee_drops = Some(fee_drops);

            let prepared = prepare_batch_all_or_nothing_for_network(
                outer_signer,
                inner_templates.clone(),
                extra_signers,
                &inner_seq_specs,
                BatchEnvelopeParams {
                    network_id: TESTNET_NETWORK_ID,
                    outer_seq_or_ticket,
                    fee_drops,
                    last_ledger_seq: lls,
                },
            )?;
            if !candidate_outer_hashes.contains(&prepared.outer_hash) {
                candidate_outer_hashes.push(prepared.outer_hash.clone());
            }

            let reply = self.rpc_call("submit", json!({ "tx_blob": prepared.outer_blob_hex }))?;
            let prelim = reply
                .get("engine_result")
                .and_then(Value::as_str)
                .unwrap_or("unknown");

            if prelim.starts_with("tes") || prelim == "terQUEUED" {
                match poll_hashes_until_final(
                    self,
                    &candidate_outer_hashes,
                    &reverted_outer_hashes,
                    validated_a,
                    lls,
                    policy,
                )? {
                    WavePollOutcome::Validated {
                        tx_hash: outer_hash,
                        ledger_index,
                        engine_result,
                        ..
                    } => {
                        if engine_result != "tesSUCCESS" {
                            return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                                tx_type: "Batch".to_string(),
                                result: engine_result,
                            }));
                        }
                        match verify_batch_inners_at_ledger(
                            self,
                            &outer_hash,
                            ledger_index,
                            &prepared.inner_hashes,
                            &mut BTreeMap::new(),
                        ) {
                            Ok(inners) => {
                                return Ok(VerifiedBatchResult {
                                    outer_hash,
                                    ledger_index,
                                    inners,
                                });
                            }
                            Err(StewardError::BatchInnerFailed {
                                outer_hash: failed_outer,
                                inner_hash,
                                detail,
                            }) => {
                                reverted_outer_hashes.push(failed_outer.clone());
                                if attempt < max_attempts && outer_ticket.is_none() {
                                    continue;
                                }
                                return Err(StewardError::BatchInnerFailed {
                                    outer_hash: failed_outer,
                                    inner_hash,
                                    detail,
                                });
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    WavePollOutcome::ExpiredConfirmed => {
                        if attempt < max_attempts {
                            continue;
                        }
                        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                            tx_type: "Batch".to_string(),
                            result: "tefMAX_LEDGER".to_string(),
                        }));
                    }
                }
            }

            if is_retryable_prelim(prelim) && attempt < max_attempts {
                sleep_nonzero(policy.poll_interval);
                continue;
            }
            return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                tx_type: "Batch".to_string(),
                result: prelim.to_string(),
            }));
        }

        Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Batch".to_string(),
            result: "max_attempts_exhausted".to_string(),
        }))
    }

    fn submit_raw_signed_tx_seeded(
        &self,
        item: &WaveTxItem<'_>,
        seed: Option<RawTxRetrySeed>,
    ) -> Result<(String, Value), StewardError> {
        if item.tx_json.get("Delegate").is_some() {
            let seat_addr = item
                .tx_json
                .get("Account")
                .and_then(Value::as_str)
                .ok_or_else(|| StewardError::Protocol("delegated tx missing Account".into()))?
                .to_string();
            return self.submit_regent_delegated_tx_seeded(
                &seat_addr,
                item.signer,
                item.tx_json.clone(),
                item.fee_floor_drops,
                item.ticket_sequence,
                item.require_tes_success,
                seed,
            );
        }
        let effective_floor = self.effective_fee_floor(&item.tx_json, item.fee_floor_drops);
        let selection = match item.ticket_sequence {
            Some(t) => TicketSelection::FixedSingle(t),
            None => TicketSelection::None,
        };
        let receipt = self.submitter.submit_raw_json_reliable_with_selection(
            self.testnet,
            RawTxSubmitSpec {
                signer: item.signer,
                tx_template: item.tx_json.clone(),
                base_drops_override: effective_floor,
                require_tes_success: item.require_tes_success,
                seed,
            },
            selection,
        )?;
        let reply = json!({
            "hash": receipt.tx_hash,
            "validated": true,
            "ledger_index": receipt.ledger_index,
            "meta": receipt.meta
        });
        Ok((receipt.tx_hash, reply))
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_regent_delegated_tx_seeded(
        &self,
        seat_address: &str,
        regent: &StandAloneAccount,
        mut tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
        seed: Option<RawTxRetrySeed>,
    ) -> Result<(String, Value), StewardError> {
        let selection = match ticket_sequence {
            Some(t) => TicketSelection::FixedSingle(t),
            None => TicketSelection::None,
        };
        let receipt = if require_tes_success && fee_floor_drops.is_none() {
            self.submitter.submit_regent_delegated_with_selection(
                self.testnet,
                seat_address,
                regent,
                tx_json,
                selection,
                seed,
            )?
        } else {
            {
                let obj = tx_json.as_object_mut().ok_or_else(|| {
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
            validate_regent_delegated_tx(&tx_json)?;
            let fee_snap = query_fee_snapshot_rpc(self);
            let regent_floor = regent_delegated_fee_drops(fee_snap.base_fee_drops, &fee_snap)
                .max(fee_floor_drops.unwrap_or(0));
            self.submitter.submit_raw_json_reliable_with_selection(
                self.testnet,
                RawTxSubmitSpec {
                    signer: regent,
                    tx_template: tx_json,
                    base_drops_override: Some(regent_floor),
                    require_tes_success,
                    seed,
                },
                selection,
            )?
        };
        let reply = json!({
            "hash": receipt.tx_hash,
            "validated": true,
            "ledger_index": receipt.ledger_index,
            "meta": receipt.meta
        });
        Ok((receipt.tx_hash, reply))
    }
}

impl<T: Transport> XrplRpcClient for TestnetLedgerClient<'_, T> {
    fn network_id(&self) -> u32 {
        TESTNET_NETWORK_ID
    }

    fn is_standalone(&self) -> bool {
        false
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, StewardError> {
        self.testnet.rpc_call(method, params)
    }

    fn lookup_tx(&self, tx_hash: &str) -> Result<Value, StewardError> {
        self.testnet.lookup_tx(tx_hash)
    }

    fn advance_ledger_if_standalone(&self) -> Result<(), StewardError> {
        Ok(())
    }

    fn verify_boot_amendments(&self) -> Result<Vec<String>, StewardError> {
        self.testnet.verify_boot_amendments()
    }
}

impl<T: Transport> StewardLedgerClient for TestnetLedgerClient<'_, T> {
    fn validated_close_time(&self) -> Result<(u64, u64), StewardError> {
        let reply = self.rpc_call(
            "ledger",
            json!({
                "ledger_index": "validated",
                "transactions": false,
                "expand": false
            }),
        )?;
        let ledger = reply
            .get("ledger")
            .ok_or_else(|| StewardError::Protocol("ledger reply missing ledger object".into()))?;
        let seq = ledger
            .get("ledger_index")
            .and_then(Value::as_u64)
            .or_else(|| {
                ledger
                    .get("ledger_index")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
            })
            .or_else(|| reply.get("ledger_index").and_then(Value::as_u64))
            .ok_or_else(|| StewardError::Protocol("ledger reply missing ledger_index".into()))?;
        let close_time = ledger
            .get("close_time")
            .and_then(Value::as_u64)
            .ok_or_else(|| StewardError::Protocol("ledger reply missing close_time".into()))?;
        Ok((seq, close_time))
    }

    fn wait_until_close_time(&self, target_ripple_close: u64) -> Result<(u64, u64), StewardError> {
        let max_polls = self.funding.close_time_max_polls.max(1);
        let mut last_close = 0_u64;
        for poll_idx in 0..max_polls {
            let (seq, close_time) = self.validated_close_time()?;
            last_close = close_time;
            if close_time >= target_ripple_close {
                return Ok((seq, close_time));
            }
            if poll_idx + 1 < max_polls {
                sleep_nonzero(self.funding.close_time_poll_interval);
            }
        }
        Err(StewardError::Protocol(format!(
            "Testnet validated close_time {last_close} did not reach {target_ripple_close} within {max_polls} polls"
        )))
    }

    fn account_lines(&self, address: &str) -> Result<Vec<TrustLineBalance>, StewardError> {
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
                obj.insert("marker".to_string(), m);
            }
            let res = self.rpc_call("account_lines", req)?;
            let Some(lines) = res.get("lines").and_then(Value::as_array) else {
                return Err(StewardError::Protocol(
                    "account_lines reply missing lines array".into(),
                ));
            };
            out.reserve(lines.len());
            for item in lines {
                let account = item
                    .get("account")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("trust line missing account".into()))?;
                let currency = item
                    .get("currency")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("trust line missing currency".into()))?;
                let balance = item
                    .get("balance")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("trust line missing balance".into()))?;
                let limit = item
                    .get("limit")
                    .and_then(Value::as_str)
                    .ok_or_else(|| StewardError::Protocol("trust line missing limit".into()))?;
                out.push(TrustLineBalance {
                    account: account.to_string(),
                    currency: currency.to_string(),
                    balance: balance.to_string(),
                    limit: limit.to_string(),
                });
            }
            match res.get("marker").cloned().filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next),
                None => return Ok(out),
            }
        }
        Err(StewardError::Protocol(
            "account_lines pagination exceeded 64 pages".into(),
        ))
    }

    fn account_sequence(&self, address: &str) -> Result<u32, StewardError> {
        let res = self.rpc_call(
            "account_info",
            json!({
                "account": address,
                "ledger_index": "current"
            }),
        )?;
        let seq = res
            .get("account_data")
            .and_then(|d| d.get("Sequence"))
            .and_then(Value::as_u64)
            .ok_or_else(|| StewardError::Protocol("account_info missing Sequence".into()))?;
        u32::try_from(seq)
            .map_err(|_| StewardError::Protocol(format!("Sequence {seq} overflows u32")))
    }

    fn fee_drops(&self) -> Result<u64, StewardError> {
        let res = self.rpc_call("fee", json!({}))?;
        let base = res
            .get("drops")
            .and_then(|d| d.get("base_fee"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .ok_or_else(|| StewardError::Protocol("fee reply missing drops.base_fee".into()))?;
        Ok(base.max(10))
    }

    fn bootstrap_funding_drops(&self, role: StewardAccountRole) -> u64 {
        match role {
            StewardAccountRole::Steward => self.funding.steward_drops,
            StewardAccountRole::Seat => self.funding.seat_drops,
            StewardAccountRole::Regent => self.funding.regent_drops,
        }
    }

    fn phoenix_funding_drops(&self, role: StewardAccountRole) -> u64 {
        match role {
            StewardAccountRole::Steward => self.funding.phoenix_steward_drops,
            StewardAccountRole::Seat => self.funding.phoenix_seat_drops,
            StewardAccountRole::Regent => self.funding.phoenix_regent_drops,
        }
    }

    fn funding_source_account(&self) -> Result<StandAloneAccount, StewardError> {
        self.treasury
            .clone_ed25519()
            .map_err(StewardError::StandAlone)
    }

    fn fund_new_account(&self, drops: u64) -> Result<(StandAloneAccount, String), StewardError> {
        let account = StandAloneAccount::generate_ed25519()?;
        let hash = self.fund_existing_account(account.address(), drops)?;
        Ok((account, hash))
    }

    fn fund_existing_account(
        &self,
        dest_address: &str,
        drops: u64,
    ) -> Result<String, StewardError> {
        let tx = json!({
            "TransactionType": "Payment",
            "Account": self.treasury.address(),
            "Destination": dest_address,
            "Amount": drops.to_string()
        });
        let receipt = self.submitter.submit_raw_json_reliable(
            self.testnet,
            &self.treasury,
            tx,
            None,
            None,
            true,
        )?;
        Ok(receipt.tx_hash)
    }

    fn submit_raw_signed_tx(
        &self,
        signer: &StandAloneAccount,
        tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError> {
        self.submit_raw_signed_tx_seeded(
            &WaveTxItem {
                signer,
                tx_json,
                fee_floor_drops,
                ticket_sequence,
                require_tes_success,
            },
            None,
        )
    }

    fn submit_regent_delegated_tx(
        &self,
        seat_address: &str,
        regent: &StandAloneAccount,
        tx_json: Value,
        fee_floor_drops: Option<u64>,
        ticket_sequence: Option<u32>,
        require_tes_success: bool,
    ) -> Result<(String, Value), StewardError> {
        self.submit_regent_delegated_tx_seeded(
            seat_address,
            regent,
            tx_json,
            fee_floor_drops,
            ticket_sequence,
            require_tes_success,
            None,
        )
    }

    fn submit_batch_all_or_nothing(
        &self,
        outer_signer: &StandAloneAccount,
        inner_templates: Vec<Value>,
        extra_signers: &[&StandAloneAccount],
        outer_ticket: Option<u32>,
        outer_ticket_pool: Option<&mut TicketPool>,
        inner_ticket_pools: Option<&mut BTreeMap<String, TicketPool>>,
    ) -> Result<VerifiedBatchResult, StewardError> {
        if let Some(outer_pool) = outer_ticket_pool {
            let mut empty_inners = BTreeMap::new();
            let inners_map = inner_ticket_pools.unwrap_or(&mut empty_inners);
            let receipt = self.submitter.submit_batch_reliable(
                self.testnet,
                BatchSubmitRequest {
                    outer_signer,
                    inner_templates,
                    extra_signers,
                    inner_base_drops: None,
                },
                outer_pool,
                inners_map,
            )?;
            return Ok(receipt.batch);
        }
        self.submit_sequence_batch_reliable(
            outer_signer,
            inner_templates,
            extra_signers,
            outer_ticket,
        )
    }

    fn submit_raw_tx_wave(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Result<Vec<(String, Value)>, StewardError> {
        self.submit_raw_tx_wave_progress(items)
            .into_iter()
            .collect()
    }

    fn submit_raw_tx_wave_progress(
        &self,
        items: Vec<WaveTxItem<'_>>,
    ) -> Vec<Result<(String, Value), StewardError>> {
        if items.is_empty() {
            return Vec::new();
        }
        if items.len() == 1 {
            let item = &items[0];
            return vec![self.submit_raw_signed_tx(
                item.signer,
                item.tx_json.clone(),
                item.fee_floor_drops,
                item.ticket_sequence,
                item.require_tes_success,
            )];
        }

        let policy = self.submitter.policy;
        let mut results: Vec<Option<Result<(String, Value), StewardError>>> =
            (0..items.len()).map(|_| None).collect();
        let mut offset = 0_usize;

        let item_accounts: Vec<&str> = items.iter().map(|i| i.signer.address()).collect();
        while offset < items.len() {
            let end = next_wave_chunk_end(&item_accounts, offset);
            let chunk = &items[offset..end];
            let validated_a = match query_validated_head_and_complete(self) {
                Ok((seq, _)) => seq,
                Err(err) => {
                    let msg = err.to_string();
                    let mut first = Some(err);
                    for slot in &mut results[offset..] {
                        if slot.is_none() {
                            *slot = Some(Err(first
                                .take()
                                .unwrap_or_else(|| StewardError::Protocol(msg.clone()))));
                        }
                    }
                    break;
                }
            };
            let lls = match u32::try_from(validated_a.saturating_add(u64::from(policy.lls_offset)))
            {
                Ok(v) => v,
                Err(_) => {
                    for slot in &mut results[offset..] {
                        if slot.is_none() {
                            *slot = Some(Err(StewardError::Protocol(
                                "wave LastLedgerSequence overflow".into(),
                            )));
                        }
                    }
                    break;
                }
            };
            let fee_snap = query_fee_snapshot_rpc(self);
            let mut seq_cursor = BTreeMap::<String, u32>::new();

            struct PendingWaveTx {
                global_idx: usize,
                hash: String,
                tx_type: String,
                require_tes_success: bool,
                seq_or_ticket: SeqOrTicket,
                fee_drops: u64,
            }
            struct RawFallbackEntry {
                global_idx: usize,
                seed: Option<RawTxRetrySeed>,
            }
            let mut pending = Vec::<PendingWaveTx>::new();
            let mut fallback_entries = Vec::<RawFallbackEntry>::new();

            for (local_i, item) in chunk.iter().enumerate() {
                let global_idx = offset + local_i;
                if item.tx_json.get("Delegate").is_some() {
                    // Delegated Regent txs are always submitted standalone via reliable Regent path.
                    fallback_entries.push(RawFallbackEntry {
                        global_idx,
                        seed: None,
                    });
                    continue;
                }
                let Some(acct) = item
                    .tx_json
                    .get("Account")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                else {
                    results[global_idx] = Some(Err(StewardError::Protocol(
                        "wave tx missing Account".into(),
                    )));
                    continue;
                };
                let seq_or_ticket = match item.ticket_sequence {
                    Some(t) => SeqOrTicket::Ticket(t),
                    None => {
                        let seq = match seq_cursor.get(&acct).copied() {
                            Some(s) => s,
                            None => match self.account_sequence(&acct) {
                                Ok(s) => s,
                                Err(err) => {
                                    results[global_idx] = Some(Err(err));
                                    continue;
                                }
                            },
                        };
                        seq_cursor.insert(acct, seq.saturating_add(1));
                        SeqOrTicket::Sequence(seq)
                    }
                };
                let base_drops = self
                    .effective_fee_floor(&item.tx_json, item.fee_floor_drops)
                    .unwrap_or(fee_snap.base_fee_drops)
                    .max(fee_snap.base_fee_drops);
                let fee_drops = compute_scaled_fee_drops(
                    base_drops,
                    &fee_snap,
                    policy.fee_safety_num,
                    policy.fee_safety_den,
                );
                let prepared = match prepare_raw_json_tx_for_network(
                    item.signer,
                    item.tx_json.clone(),
                    TESTNET_NETWORK_ID,
                    fee_drops,
                    lls,
                    seq_or_ticket,
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        results[global_idx] = Some(Err(err));
                        continue;
                    }
                };
                let submit_reply =
                    match self.rpc_call("submit", json!({ "tx_blob": prepared.blob_hex })) {
                        Ok(reply) => reply,
                        Err(err) => {
                            results[global_idx] = Some(Err(err));
                            continue;
                        }
                    };
                let prelim = submit_reply
                    .get("engine_result")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if prelim.starts_with("tes") || prelim == "terQUEUED" {
                    pending.push(PendingWaveTx {
                        global_idx,
                        hash: prepared.local_hash,
                        tx_type: prepared.tx_type,
                        require_tes_success: item.require_tes_success,
                        seq_or_ticket,
                        fee_drops,
                    });
                } else if is_retryable_prelim(prelim) {
                    fallback_entries.push(RawFallbackEntry {
                        global_idx,
                        seed: Some(RawTxRetrySeed {
                            candidate_hashes: vec![prepared.local_hash],
                            seq_or_ticket: Some(seq_or_ticket),
                            submitted_at_ledger_a: validated_a,
                            last_ledger_seq: lls,
                            last_fee_drops: Some(fee_drops),
                            confirmed_expired: true,
                        }),
                    });
                } else {
                    results[global_idx] =
                        Some(Err(StewardError::StandAlone(StandAloneError::TxFailed {
                            tx_type: prepared.tx_type,
                            result: prelim.to_string(),
                        })));
                }
            }

            // Shared polling loop across all pending txs in this chunk.
            if !pending.is_empty() && !self.is_standalone() && !policy.poll_interval.is_zero() {
                std::thread::sleep(Duration::from_millis(1_000));
            }
            let max_polls = policy.max_polls_per_attempt.max(1);
            for poll_idx in 0..max_polls {
                if pending.is_empty() {
                    break;
                }
                let mut still_pending = Vec::new();
                for entry in pending {
                    match lookup_validated_tx_primary(self, &entry.hash) {
                        Ok(Some((ledger_index, engine_result, meta))) => {
                            if entry.require_tes_success && engine_result != "tesSUCCESS" {
                                results[entry.global_idx] = Some(Err(StewardError::StandAlone(
                                    StandAloneError::TxFailed {
                                        tx_type: entry.tx_type,
                                        result: engine_result,
                                    },
                                )));
                            } else {
                                results[entry.global_idx] = Some(Ok((
                                    entry.hash.clone(),
                                    json!({
                                        "hash": entry.hash,
                                        "validated": true,
                                        "ledger_index": ledger_index,
                                        "meta": meta
                                    }),
                                )));
                            }
                        }
                        Ok(None) => still_pending.push(entry),
                        Err(err) => {
                            results[entry.global_idx] = Some(Err(err));
                        }
                    }
                }
                pending = still_pending;
                if pending.is_empty() {
                    break;
                }
                let (val_seq, complete_ledgers) = match query_validated_head_and_complete(self) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let msg = err.to_string();
                        let mut first = Some(err);
                        for entry in pending.drain(..) {
                            results[entry.global_idx] = Some(Err(first
                                .take()
                                .unwrap_or_else(|| StewardError::Protocol(msg.clone()))));
                        }
                        break;
                    }
                };
                if val_seq > u64::from(lls) {
                    // Re-check once after crossing LLS before declaring expiry.
                    let mut expired = Vec::new();
                    for entry in pending {
                        match lookup_validated_tx(self, &entry.hash) {
                            Ok(Some((ledger_index, engine_result, meta))) => {
                                if entry.require_tes_success && engine_result != "tesSUCCESS" {
                                    results[entry.global_idx] = Some(Err(
                                        StewardError::StandAlone(StandAloneError::TxFailed {
                                            tx_type: entry.tx_type,
                                            result: engine_result,
                                        }),
                                    ));
                                } else {
                                    results[entry.global_idx] = Some(Ok((
                                        entry.hash.clone(),
                                        json!({
                                            "hash": entry.hash,
                                            "validated": true,
                                            "ledger_index": ledger_index,
                                            "meta": meta
                                        }),
                                    )));
                                }
                            }
                            Ok(None) => expired.push(entry),
                            Err(err) => {
                                results[entry.global_idx] = Some(Err(err));
                            }
                        }
                    }
                    pending = Vec::new();
                    if !expired.is_empty() {
                        if !complete_ledgers_covers(&complete_ledgers, validated_a, u64::from(lls))
                        {
                            for e in expired {
                                results[e.global_idx] = Some(Err(StewardError::HistoryGap {
                                    start_ledger: validated_a,
                                    end_ledger: u64::from(lls),
                                    complete_ledgers: complete_ledgers.clone(),
                                }));
                            }
                        } else {
                            for e in expired {
                                fallback_entries.push(RawFallbackEntry {
                                    global_idx: e.global_idx,
                                    seed: Some(RawTxRetrySeed {
                                        candidate_hashes: vec![e.hash],
                                        seq_or_ticket: Some(e.seq_or_ticket),
                                        submitted_at_ledger_a: validated_a,
                                        last_ledger_seq: lls,
                                        last_fee_drops: Some(e.fee_drops),
                                        confirmed_expired: true,
                                    }),
                                });
                            }
                        }
                    }
                    break;
                }
                if poll_idx + 1 < max_polls {
                    sleep_nonzero(policy.poll_interval);
                }
            }
            for e in pending {
                // Wave timed out before `val_seq > lls`: preserve candidate hash, ticket/seq,
                // and `confirmed_expired = false` so fallback polls until finality/expiry
                // before attempting any replacement submission.
                fallback_entries.push(RawFallbackEntry {
                    global_idx: e.global_idx,
                    seed: Some(RawTxRetrySeed {
                        candidate_hashes: vec![e.hash],
                        seq_or_ticket: Some(e.seq_or_ticket),
                        submitted_at_ledger_a: validated_a,
                        last_ledger_seq: lls,
                        last_fee_drops: Some(e.fee_drops),
                        confirmed_expired: false,
                    }),
                });
            }

            // Retry any expired/deferred items individually via full TestnetSubmitter state machine.
            fallback_entries.sort_by_key(|entry| entry.global_idx);
            fallback_entries.dedup_by_key(|entry| entry.global_idx);
            for entry in fallback_entries {
                let item = &items[entry.global_idx];
                results[entry.global_idx] =
                    Some(self.submit_raw_signed_tx_seeded(item, entry.seed));
            }
            offset = end;
        }

        results
            .into_iter()
            .map(|opt| {
                opt.unwrap_or_else(|| {
                    Err(StewardError::Protocol(
                        "missing wave tx result after chunk completion".into(),
                    ))
                })
            })
            .collect()
    }

    fn submit_batch_wave(
        &self,
        items: Vec<WaveBatchItem<'_>>,
        outer_ticket_pool: &mut TicketPool,
        inner_ticket_pools: &mut BTreeMap<String, TicketPool>,
    ) -> Result<Vec<VerifiedBatchResult>, StewardError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let policy = self.submitter.policy;
        let mut results: Vec<Option<VerifiedBatchResult>> = vec![None; items.len()];
        let mut offset = 0_usize;

        let batch_accounts: Vec<&str> = items.iter().map(|i| i.outer_signer.address()).collect();
        while offset < items.len() {
            let end = next_wave_chunk_end(&batch_accounts, offset);
            let chunk = &items[offset..end];
            let (validated_a, _) = query_validated_head_and_complete(self)?;
            let lls = u32::try_from(validated_a.saturating_add(u64::from(policy.lls_offset)))
                .map_err(|_| {
                    StewardError::Protocol("batch wave LastLedgerSequence overflow".into())
                })?;
            let fee_snap = query_fee_snapshot_rpc(self);

            struct PendingWaveBatch {
                global_idx: usize,
                outer_hash: String,
                inner_hashes: Vec<String>,
                outer_ticket: u32,
                inner_tickets: Vec<(String, u32)>,
                fee_drops: u64,
            }
            struct BatchRetryEntry {
                global_idx: usize,
                seed: BatchRetrySeed,
            }
            let make_batch_seed = |outer_ticket: Option<u32>,
                                   inner_tickets: Vec<(String, u32)>,
                                   outer_hash: String,
                                   inner_hashes: Vec<String>,
                                   reverted: bool,
                                   fee_drops: u64,
                                   confirmed_expired: bool| {
                let (inner_accounts, inner_ticket_seqs): (Vec<String>, Vec<u32>) =
                    inner_tickets.into_iter().unzip();
                let mut inner_hashes_by_outer = BTreeMap::new();
                inner_hashes_by_outer.insert(outer_hash.clone(), inner_hashes);
                let reverted_outer_hashes = if reverted {
                    vec![outer_hash.clone()]
                } else {
                    Vec::new()
                };
                BatchRetrySeed {
                    outer_ticket,
                    inner_accounts,
                    inner_tickets: inner_ticket_seqs,
                    candidate_outer_hashes: vec![outer_hash],
                    reverted_outer_hashes,
                    inner_hashes_by_outer,
                    submitted_at_ledger_a: validated_a,
                    last_ledger_seq: lls,
                    last_fee_drops: Some(fee_drops),
                    confirmed_expired,
                }
            };
            let mut pending = Vec::<PendingWaveBatch>::new();
            let mut retry_entries = Vec::<BatchRetryEntry>::new();

            for (local_i, item) in chunk.iter().enumerate() {
                let global_idx = offset + local_i;
                let outer_addr = item.outer_signer.address();
                let outer_uses_inner_map = inner_ticket_pools.contains_key(outer_addr);
                let outer_ticket = if outer_uses_inner_map {
                    inner_ticket_pools
                        .get_mut(outer_addr)
                        .and_then(TicketPool::pop)
                } else {
                    outer_ticket_pool.pop()
                }
                .ok_or_else(|| {
                    StewardError::TicketPoolExhausted(format!(
                        "batch wave exhausted outer ticket for {outer_addr}"
                    ))
                })?;
                let mut inner_specs = Vec::with_capacity(item.inner_templates.len());
                let mut allocated_inners = Vec::with_capacity(item.inner_templates.len());
                for inner in &item.inner_templates {
                    let acct = inner
                        .get("Account")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            StewardError::Protocol("inner Batch tx missing Account".into())
                        })?
                        .to_string();
                    let t = if let Some(pool) = inner_ticket_pools.get_mut(&acct) {
                        pool.pop()
                    } else if (!outer_uses_inner_map && acct == outer_addr)
                        || (outer_uses_inner_map
                            && item.extra_signers.iter().any(|s| s.address() == acct))
                    {
                        outer_ticket_pool.pop()
                    } else {
                        None
                    }
                    .ok_or_else(|| {
                        StewardError::TicketPoolExhausted(format!(
                            "batch wave exhausted inner ticket for {acct}"
                        ))
                    })?;
                    inner_specs.push(SeqOrTicket::Ticket(t));
                    allocated_inners.push((acct, t));
                }

                let inner_costs = vec![fee_snap.base_fee_drops; item.inner_templates.len()];
                let extra_cnt =
                    count_distinct_extra(item.outer_signer.address(), &item.inner_templates);
                let batch_base =
                    batch_base_fee_drops(extra_cnt, &inner_costs, fee_snap.base_fee_drops);
                let fee_drops = compute_scaled_fee_drops(
                    batch_base,
                    &fee_snap,
                    policy.fee_safety_num,
                    policy.fee_safety_den,
                );
                let prepared = prepare_batch_all_or_nothing_for_network(
                    item.outer_signer,
                    item.inner_templates.clone(),
                    &item.extra_signers,
                    &inner_specs,
                    BatchEnvelopeParams {
                        network_id: TESTNET_NETWORK_ID,
                        outer_seq_or_ticket: SeqOrTicket::Ticket(outer_ticket),
                        fee_drops,
                        last_ledger_seq: lls,
                    },
                )?;
                let submit_reply =
                    self.rpc_call("submit", json!({ "tx_blob": prepared.outer_blob_hex }))?;
                let prelim = submit_reply
                    .get("engine_result")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if prelim.starts_with("tes") || prelim == "terQUEUED" {
                    pending.push(PendingWaveBatch {
                        global_idx,
                        outer_hash: prepared.outer_hash,
                        inner_hashes: prepared.inner_hashes,
                        outer_ticket,
                        inner_tickets: allocated_inners,
                        fee_drops,
                    });
                } else if is_retryable_prelim(prelim) {
                    retry_entries.push(BatchRetryEntry {
                        global_idx,
                        seed: make_batch_seed(
                            Some(outer_ticket),
                            allocated_inners,
                            prepared.outer_hash,
                            prepared.inner_hashes,
                            false,
                            fee_drops,
                            true,
                        ),
                    });
                } else {
                    return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                        tx_type: "Batch".to_string(),
                        result: prelim.to_string(),
                    }));
                }
            }

            let mut expanded_ledger_cache = BTreeMap::<u64, BTreeMap<String, Value>>::new();
            if !pending.is_empty() && !self.is_standalone() && !policy.poll_interval.is_zero() {
                std::thread::sleep(Duration::from_millis(1_000));
            }
            let max_polls = policy.max_polls_per_attempt.max(1);
            for poll_idx in 0..max_polls {
                if pending.is_empty() {
                    break;
                }
                let mut still_pending = Vec::new();
                for entry in pending {
                    match lookup_validated_tx_primary(self, &entry.outer_hash)? {
                        Some((ledger_index, engine_result, _)) => {
                            if engine_result != "tesSUCCESS" {
                                return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                                    tx_type: "Batch".to_string(),
                                    result: engine_result,
                                }));
                            }
                            match verify_batch_inners_at_ledger(
                                self,
                                &entry.outer_hash,
                                ledger_index,
                                &entry.inner_hashes,
                                &mut expanded_ledger_cache,
                            ) {
                                Ok(inners) => {
                                    results[entry.global_idx] = Some(VerifiedBatchResult {
                                        outer_hash: entry.outer_hash,
                                        ledger_index,
                                        inners,
                                    });
                                }
                                Err(StewardError::BatchInnerFailed { .. }) => {
                                    // Outer ticket burned; inner tickets unconsumed -> preserve inner tickets!
                                    retry_entries.push(BatchRetryEntry {
                                        global_idx: entry.global_idx,
                                        seed: make_batch_seed(
                                            None,
                                            entry.inner_tickets,
                                            entry.outer_hash,
                                            entry.inner_hashes,
                                            true,
                                            entry.fee_drops,
                                            true,
                                        ),
                                    });
                                }
                                Err(err) => return Err(err),
                            }
                        }
                        None => still_pending.push(entry),
                    }
                }
                pending = still_pending;
                if pending.is_empty() {
                    break;
                }
                let (val_seq, complete_ledgers) = query_validated_head_and_complete(self)?;
                if val_seq > u64::from(lls) {
                    let mut expired = Vec::new();
                    for entry in pending {
                        match lookup_validated_tx(self, &entry.outer_hash)? {
                            Some((ledger_index, engine_result, _)) => {
                                if engine_result != "tesSUCCESS" {
                                    return Err(StewardError::StandAlone(
                                        StandAloneError::TxFailed {
                                            tx_type: "Batch".to_string(),
                                            result: engine_result,
                                        },
                                    ));
                                }
                                match verify_batch_inners_at_ledger(
                                    self,
                                    &entry.outer_hash,
                                    ledger_index,
                                    &entry.inner_hashes,
                                    &mut expanded_ledger_cache,
                                ) {
                                    Ok(inners) => {
                                        results[entry.global_idx] = Some(VerifiedBatchResult {
                                            outer_hash: entry.outer_hash,
                                            ledger_index,
                                            inners,
                                        });
                                    }
                                    Err(StewardError::BatchInnerFailed { .. }) => {
                                        retry_entries.push(BatchRetryEntry {
                                            global_idx: entry.global_idx,
                                            seed: make_batch_seed(
                                                None,
                                                entry.inner_tickets,
                                                entry.outer_hash,
                                                entry.inner_hashes,
                                                true,
                                                entry.fee_drops,
                                                true,
                                            ),
                                        });
                                    }
                                    Err(err) => return Err(err),
                                }
                            }
                            None => expired.push(entry),
                        }
                    }
                    pending = Vec::new();
                    if !expired.is_empty() {
                        if !complete_ledgers_covers(&complete_ledgers, validated_a, u64::from(lls))
                        {
                            return Err(StewardError::HistoryGap {
                                start_ledger: validated_a,
                                end_ledger: u64::from(lls),
                                complete_ledgers,
                            });
                        }
                        for e in expired {
                            retry_entries.push(BatchRetryEntry {
                                global_idx: e.global_idx,
                                seed: make_batch_seed(
                                    Some(e.outer_ticket),
                                    e.inner_tickets,
                                    e.outer_hash,
                                    e.inner_hashes,
                                    false,
                                    e.fee_drops,
                                    true,
                                ),
                            });
                        }
                    }
                    break;
                }
                if poll_idx + 1 < max_polls {
                    sleep_nonzero(policy.poll_interval);
                }
            }
            for e in pending {
                // Poll timed out with `val_seq <= lls`: keep candidate outer + inner hashes,
                // allocated tickets, and `confirmed_expired = false` so fallback waits for
                // prior candidate finality/expiry before submitting a replacement Batch.
                retry_entries.push(BatchRetryEntry {
                    global_idx: e.global_idx,
                    seed: make_batch_seed(
                        Some(e.outer_ticket),
                        e.inner_tickets,
                        e.outer_hash,
                        e.inner_hashes,
                        false,
                        e.fee_drops,
                        false,
                    ),
                });
            }

            // Re-submit or finish polling any deferred batches via seeded `submit_batch_reliable_seeded`,
            // preserving unconsumed tickets and prior candidate outer hashes!
            for retry in retry_entries {
                let idx = retry.global_idx;
                let item = &items[idx];
                let outer_addr = item.outer_signer.address();
                let outer_uses_inner_map = inner_ticket_pools.contains_key(outer_addr);
                let receipt = if outer_uses_inner_map {
                    let mut seat_outer_pool =
                        inner_ticket_pools.remove(outer_addr).unwrap_or_default();
                    let fallback_extra_addr = item
                        .extra_signers
                        .iter()
                        .map(|s| s.address().to_owned())
                        .find(|addr| !inner_ticket_pools.contains_key(addr));
                    if let Some(ref extra_addr) = fallback_extra_addr {
                        inner_ticket_pools
                            .insert(extra_addr.clone(), std::mem::take(outer_ticket_pool));
                    }
                    let retry_res = self.submitter.submit_batch_reliable_seeded(
                        self.testnet,
                        BatchSubmitRequest {
                            outer_signer: item.outer_signer,
                            inner_templates: item.inner_templates.clone(),
                            extra_signers: &item.extra_signers,
                            inner_base_drops: None,
                        },
                        &mut seat_outer_pool,
                        inner_ticket_pools,
                        Some(retry.seed),
                    );
                    if let Some(extra_addr) = fallback_extra_addr
                        && let Some(restored) = inner_ticket_pools.remove(&extra_addr)
                    {
                        *outer_ticket_pool = restored;
                    }
                    inner_ticket_pools.insert(outer_addr.to_owned(), seat_outer_pool);
                    retry_res?
                } else {
                    self.submitter.submit_batch_reliable_seeded(
                        self.testnet,
                        BatchSubmitRequest {
                            outer_signer: item.outer_signer,
                            inner_templates: item.inner_templates.clone(),
                            extra_signers: &item.extra_signers,
                            inner_base_drops: None,
                        },
                        outer_ticket_pool,
                        inner_ticket_pools,
                        Some(retry.seed),
                    )?
                };
                results[idx] = Some(receipt.batch);
            }
            offset = end;
        }

        let mut finalized = Vec::with_capacity(results.len());
        for opt in results {
            let batch = opt.ok_or_else(|| {
                StewardError::Protocol("missing batch wave result after chunk completion".into())
            })?;
            finalized.push(batch);
        }
        Ok(finalized)
    }
}

// ============================================================================
// Master Treasury Pre-warming + Ephemeral Local Treasury File (Zero-Secret Logs)
// ============================================================================

/// Redacting holder for an ephemeral Testnet Master Treasury keypair + seed.
///
/// Its `Debug` implementation never prints the seed or private key.
pub struct TestnetTreasuryKey {
    account: StandAloneAccount,
    seed: String,
}

impl fmt::Debug for TestnetTreasuryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestnetTreasuryKey")
            .field("address", &self.account.address())
            .field("seed", &"<redacted>")
            .finish()
    }
}

impl TestnetTreasuryKey {
    /// Construct from an ed25519 Testnet seed (`sEd...`), validating derivation.
    pub fn from_ed25519_seed(seed: &str) -> Result<Self, StewardError> {
        let account = StandAloneAccount::from_ed25519_seed(seed)?;
        Ok(Self {
            account,
            seed: seed.to_string(),
        })
    }

    /// Borrow the underlying signing [`StandAloneAccount`].
    #[must_use]
    pub const fn account(&self) -> &StandAloneAccount {
        &self.account
    }

    /// Classic `r...` address of the Master Treasury.
    #[must_use]
    pub fn address(&self) -> &str {
        self.account.address()
    }

    /// Clone the signing [`StandAloneAccount`] without exposing the raw seed text.
    pub fn clone_account(&self) -> Result<StandAloneAccount, StewardError> {
        self.account
            .clone_ed25519()
            .map_err(StewardError::StandAlone)
    }
}

#[derive(Serialize, Deserialize)]
struct EphemeralTreasuryDiskJson {
    network_id: u32,
    address: String,
    seed: String,
}

/// Verify that `treasury_path` lies strictly outside every forbidden root (e.g. git repository
/// root and receipt directory), failing closed on relative traversal or containment.
pub fn validate_treasury_file_outside_dirs(
    treasury_path: &Path,
    forbidden_roots: &[&Path],
) -> Result<PathBuf, StewardError> {
    let abs = if treasury_path.is_absolute() {
        treasury_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| StewardError::Protocol(format!("resolve cwd for treasury path: {e}")))?
            .join(treasury_path)
    };
    let normalized = normalize_lexical_or_canonical(&abs)?;
    for root in forbidden_roots {
        let norm_root = normalize_lexical_or_canonical(root)?;
        if path_is_within(&normalized, &norm_root) {
            return Err(StewardError::Protocol(
                "refusing treasury file path inside git repository or receipt directory; choose a path in the OS temp directory".into(),
            ));
        }
    }
    Ok(normalized)
}

/// Save an ephemeral Testnet Master Treasury key strictly outside `forbidden_roots` (never logging
/// or printing the seed).
pub fn save_ephemeral_treasury(
    path: &Path,
    forbidden_roots: &[&Path],
    key: &TestnetTreasuryKey,
) -> Result<(), StewardError> {
    let safe = validate_treasury_file_outside_dirs(path, forbidden_roots)?;
    if let Some(parent) = safe.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            StewardError::Storage(format!("create ephemeral treasury parent dir failed: {e}"))
        })?;
    }
    let payload = EphemeralTreasuryDiskJson {
        network_id: TESTNET_NETWORK_ID,
        address: key.address().to_string(),
        seed: key.seed.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| StewardError::Storage(format!("serialize ephemeral treasury failed: {e}")))?;
    fs::write(&safe, bytes)
        .map_err(|e| StewardError::Storage(format!("write ephemeral treasury file failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&safe, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Load an existing ephemeral Testnet Master Treasury key strictly from outside `forbidden_roots`.
/// Returns `Ok(None)` if the file does not exist yet.
pub fn load_ephemeral_treasury(
    path: &Path,
    forbidden_roots: &[&Path],
) -> Result<Option<TestnetTreasuryKey>, StewardError> {
    let safe = validate_treasury_file_outside_dirs(path, forbidden_roots)?;
    if !safe.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&safe)
        .map_err(|e| StewardError::Storage(format!("read ephemeral treasury file failed: {e}")))?;
    let parsed: EphemeralTreasuryDiskJson = serde_json::from_slice(&bytes)
        .map_err(|e| StewardError::Storage(format!("parse ephemeral treasury JSON failed: {e}")))?;
    if parsed.network_id != TESTNET_NETWORK_ID {
        return Err(StewardError::Protocol(format!(
            "ephemeral treasury file network_id {} != Testnet ({TESTNET_NETWORK_ID})",
            parsed.network_id
        )));
    }
    let key = TestnetTreasuryKey::from_ed25519_seed(&parsed.seed)?;
    if key.address() != parsed.address {
        return Err(StewardError::Protocol(
            "ephemeral treasury seed does not derive to recorded address".into(),
        ));
    }
    Ok(Some(key))
}

/// HTTP response returned by a Testnet faucet endpoint (preserving `429 Retry-After`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaucetHttpResponse {
    /// HTTP status code (`200`, `201`, `429`, `503`, ...).
    pub status: u16,
    /// Parsed integer seconds from HTTP `Retry-After` response header, if present.
    pub retry_after_secs: Option<u64>,
    /// Parsed JSON body when valid JSON was returned.
    pub body_json: Option<Value>,
    /// Raw text body (truncated/safe for diagnostics).
    pub body_text: String,
}

/// Minimal faucet HTTP transport abstraction so HTTP `429 Retry-After` backoff and donor sweeps
/// are tested 100% offline.
pub trait FaucetTransport {
    /// Issue a `POST` funding request to `faucet_url`.
    fn post_faucet(&self, faucet_url: &str) -> Result<FaucetHttpResponse, String>;
}

/// Production HTTPS faucet transport backed by a pooled `ureq 3.5` agent (reads HTTP `429` +
/// `Retry-After` without discarding headers as transport errors).
#[derive(Debug, Clone)]
pub struct UreqFaucetTransport {
    agent: ureq::Agent,
}

impl Default for UreqFaucetTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqFaucetTransport {
    fn build_with(https_only: bool, timeout: Duration) -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(https_only)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .build()
            .new_agent();
        Self { agent }
    }

    /// Construct the production HTTPS-only Testnet faucet transport (`30s` timeout).
    #[must_use]
    pub fn new() -> Self {
        Self::build_with(true, Duration::from_secs(30))
    }

    #[cfg(test)]
    pub(crate) fn new_allow_http_for_loopback_test() -> Self {
        Self::build_with(false, Duration::from_secs(5))
    }
}

impl FaucetTransport for UreqFaucetTransport {
    fn post_faucet(&self, faucet_url: &str) -> Result<FaucetHttpResponse, String> {
        let mut resp = self
            .agent
            .post(faucet_url)
            .send_json(json!({ "userAgent": "merchant-league" }))
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let body_text = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .map_err(|e| e.to_string())?;
        let body_json = serde_json::from_str::<Value>(&body_text).ok();
        Ok(FaucetHttpResponse {
            status,
            retry_after_secs,
            body_json,
            body_text,
        })
    }
}

/// Tuning parameters for [`prewarm_testnet_treasury`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreasuryPrewarmPolicy {
    /// Target minimum Master Treasury XRP balance in drops (`400 XRP` default).
    pub target_xrp_drops: u64,
    /// Testnet faucet URL (`TESTNET_FAUCET` default).
    pub faucet_url: String,
    /// Maximum total faucet funding grants attempted (`12` default).
    pub max_faucet_calls: u32,
    /// Maximum HTTP `429`/`5xx` retries per single faucet grant (`6` default).
    pub max_retries_per_grant: u32,
    /// Delay inserted between consecutive faucet calls to avoid triggering `429` (`3s` default).
    pub inter_call_delay: Duration,
    /// Fallback backoff base delay when `429` omits `Retry-After` (`10s` default).
    pub fallback_rate_limit_backoff: Duration,
    /// Maximum `Retry-After` sleep cap (`120s` default).
    pub max_retry_after_secs: u64,
    /// Extra buffer left on ephemeral donor accounts above `base_reserve` (`0.1 XRP` default).
    pub donor_reserve_buffer_drops: u64,
    /// Polling delay while waiting for a freshly faucet-funded account to appear on ledger.
    pub account_wait_poll: Duration,
    /// Maximum polls waiting for a freshly faucet-funded account to appear on ledger.
    pub account_wait_max_polls: u32,
}

impl Default for TreasuryPrewarmPolicy {
    fn default() -> Self {
        Self {
            target_xrp_drops: DEFAULT_TARGET_TREASURY_DROPS,
            faucet_url: TESTNET_FAUCET.to_string(),
            max_faucet_calls: 12,
            max_retries_per_grant: 6,
            inter_call_delay: Duration::from_secs(3),
            fallback_rate_limit_backoff: Duration::from_secs(10),
            max_retry_after_secs: 120,
            donor_reserve_buffer_drops: 100_000,
            account_wait_poll: Duration::from_secs(1),
            account_wait_max_polls: 30,
        }
    }
}

/// Secret-free telemetry returned by [`prewarm_testnet_treasury`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreasuryPrewarmReport {
    /// Classic `r...` address of the pre-warmed Master Treasury (zero seeds).
    pub treasury_address: String,
    /// `true` when an existing live Master Treasury account was reused without replacing it.
    pub reused_existing_treasury: bool,
    /// Master Treasury balance observed before pre-warming (or `0` when newly funded).
    pub initial_balance_drops: u64,
    /// Master Treasury balance verified on validated ledger after pre-warming.
    pub final_balance_drops: u64,
    /// Total successful faucet funding calls issued (master + ephemeral donors).
    pub faucet_calls: u32,
    /// Number of ephemeral donor accounts swept into Master Treasury.
    pub donors_swept: u32,
    /// Total XRP drops swept from ephemeral donors into Master Treasury.
    pub donor_swept_drops: u64,
    /// Number of HTTP `429` / transient faucet retries honored with backoff.
    pub rate_limit_retries: u32,
}

/// Pre-warm a single public XRPL Testnet Master Treasury to `>= policy.target_xrp_drops`
/// (`400 XRP` default) using spaced faucet grants (honoring HTTP `429 Retry-After`) and sweeping
/// ephemeral donor balances minus reserve buffer into Master Treasury.
///
/// If `existing_treasury` is `Some(key)` and still exists on the live Testnet ledger, it is reused
/// and topped up if below `policy.target_xrp_drops`; if the Testnet was reset (`actNotFound`), a
/// fresh Master Treasury is automatically funded instead.
pub fn prewarm_testnet_treasury<T: Transport, F: FaucetTransport>(
    testnet: &Testnet<T>,
    faucet: &F,
    submit_policy: SubmitPolicy,
    existing_treasury: Option<TestnetTreasuryKey>,
    policy: &TreasuryPrewarmPolicy,
) -> Result<(TestnetTreasuryKey, TreasuryPrewarmReport), StewardError> {
    let submitter = TestnetSubmitter::new(submit_policy);
    let mut faucet_calls = 0_u32;
    let mut donors_swept = 0_u32;
    let mut donor_swept_drops = 0_u64;
    let mut rate_limit_retries = 0_u32;

    let (master_key, reused_existing, initial_balance_drops) = match existing_treasury {
        Some(key) => match query_account_xrp_drops_if_exists(testnet, key.address())? {
            Some(bal) => (key, true, bal),
            None => {
                let (fresh, retries) = request_faucet_grant_with_backoff(faucet, policy)?;
                faucet_calls += 1;
                rate_limit_retries += retries;
                wait_for_validated_account(
                    testnet,
                    fresh.address(),
                    policy.account_wait_poll,
                    policy.account_wait_max_polls,
                )?;
                let bal = query_account_xrp_drops(testnet, fresh.address())?;
                (fresh, false, bal)
            }
        },
        None => {
            let (fresh, retries) = request_faucet_grant_with_backoff(faucet, policy)?;
            faucet_calls += 1;
            rate_limit_retries += retries;
            wait_for_validated_account(
                testnet,
                fresh.address(),
                policy.account_wait_poll,
                policy.account_wait_max_polls,
            )?;
            let bal = query_account_xrp_drops(testnet, fresh.address())?;
            (fresh, false, bal)
        }
    };

    let mut current_balance = initial_balance_drops;
    while current_balance < policy.target_xrp_drops && faucet_calls < policy.max_faucet_calls {
        sleep_nonzero(policy.inter_call_delay);
        let (donor, retries) = request_faucet_grant_with_backoff(faucet, policy)?;
        faucet_calls += 1;
        rate_limit_retries += retries;
        wait_for_validated_account(
            testnet,
            donor.address(),
            policy.account_wait_poll,
            policy.account_wait_max_polls,
        )?;
        let (donor_bal, donor_owners) = query_account_balance_and_owners(testnet, donor.address())?;
        let sweepable = compute_sweepable_xrp_drops(
            donor_bal,
            donor_owners,
            DEFAULT_BASE_RESERVE_DROPS,
            DEFAULT_OWNER_RESERVE_DROPS,
            policy.donor_reserve_buffer_drops,
            100,
        );
        if sweepable > 0 {
            let sweep_tx = json!({
                "TransactionType": "Payment",
                "Account": donor.address(),
                "Destination": master_key.address(),
                "Amount": sweepable.to_string()
            });
            let _ = submitter.submit_raw_json_reliable(
                testnet,
                donor.account(),
                sweep_tx,
                None,
                None,
                true,
            )?;
            donors_swept += 1;
            donor_swept_drops = donor_swept_drops.saturating_add(sweepable);
        }
        // Drop donor key immediately so ephemeral donor seeds never persist.
        drop(donor);
        current_balance = query_account_xrp_drops(testnet, master_key.address())?;
    }

    if current_balance < policy.target_xrp_drops {
        return Err(StewardError::Protocol(format!(
            "Master Treasury {} reached {current_balance} drops after {faucet_calls} faucet calls, below target {} drops",
            master_key.address(),
            policy.target_xrp_drops
        )));
    }

    let report = TreasuryPrewarmReport {
        treasury_address: master_key.address().to_string(),
        reused_existing_treasury: reused_existing,
        initial_balance_drops,
        final_balance_drops: current_balance,
        faucet_calls,
        donors_swept,
        donor_swept_drops,
        rate_limit_retries,
    };
    Ok((master_key, report))
}

fn request_faucet_grant_with_backoff<F: FaucetTransport>(
    faucet: &F,
    policy: &TreasuryPrewarmPolicy,
) -> Result<(TestnetTreasuryKey, u32), StewardError> {
    let max_attempts = policy.max_retries_per_grant.max(1);
    let mut retries = 0_u32;
    let mut last_err = String::new();

    for attempt in 0..max_attempts {
        match faucet.post_faucet(&policy.faucet_url) {
            Ok(resp) if resp.status == 200 || resp.status == 201 => {
                let body = resp.body_json.ok_or_else(|| {
                    StewardError::Protocol("Testnet faucet returned non-JSON 200 response".into())
                })?;
                let seed = body
                    .get("seed")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        body.get("account")
                            .and_then(|a| a.get("secret"))
                            .and_then(Value::as_str)
                    })
                    .ok_or_else(|| {
                        StewardError::Protocol("Testnet faucet reply missing seed".into())
                    })?;
                let reported = body
                    .get("account")
                    .and_then(|a| {
                        a.get("classicAddress")
                            .and_then(Value::as_str)
                            .or_else(|| a.get("address").and_then(Value::as_str))
                    })
                    .ok_or_else(|| {
                        StewardError::Protocol("Testnet faucet reply missing address".into())
                    })?;
                let key = TestnetTreasuryKey::from_ed25519_seed(seed)?;
                if key.address() != reported {
                    return Err(StewardError::Protocol(format!(
                        "Testnet faucet seed derives to {}, not reported {reported}",
                        key.address()
                    )));
                }
                return Ok((key, retries));
            }
            Ok(resp) if resp.status == 429 || resp.status >= 500 => {
                last_err = format!("HTTP {}", resp.status);
                if attempt + 1 < max_attempts {
                    retries += 1;
                    let wait = match resp.retry_after_secs {
                        Some(secs) => {
                            Duration::from_secs(secs.clamp(1, policy.max_retry_after_secs))
                        }
                        None => {
                            let mult = 1_u32.checked_shl(attempt.min(4)).unwrap_or(16);
                            let base_ms = policy
                                .fallback_rate_limit_backoff
                                .as_millis()
                                .saturating_mul(u128::from(mult));
                            let cap_ms =
                                u128::from(policy.max_retry_after_secs).saturating_mul(1_000);
                            Duration::from_millis(
                                u64::try_from(base_ms.min(cap_ms)).unwrap_or(u64::MAX),
                            )
                        }
                    };
                    sleep_nonzero(wait);
                }
            }
            Ok(resp) => {
                return Err(StewardError::Protocol(format!(
                    "Testnet faucet rejected request with HTTP {}",
                    resp.status
                )));
            }
            Err(err) => {
                last_err = err;
                if attempt + 1 < max_attempts {
                    retries += 1;
                    sleep_nonzero(policy.fallback_rate_limit_backoff);
                }
            }
        }
    }

    Err(StewardError::Protocol(format!(
        "Testnet faucet failed after {max_attempts} attempts: {last_err}"
    )))
}

// ============================================================================
// Internal Helpers
// ============================================================================

fn ensure_reply_tes_success(tx_type: &str, reply: &Value) -> Result<(), StewardError> {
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
            tx_type: tx_type.to_string(),
            result: result.to_string(),
        }));
    }
    Ok(())
}

fn query_account_xrp_drops_if_exists(
    client: &dyn XrplRpcClient,
    address: &str,
) -> Result<Option<u64>, StewardError> {
    match client.rpc_call(
        "account_info",
        json!({ "account": address, "ledger_index": "validated" }),
    ) {
        Ok(reply) => {
            let bal = reply
                .get("account_data")
                .and_then(|d| d.get("Balance"))
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| {
                    StewardError::Protocol("account_info missing account_data.Balance".into())
                })?;
            Ok(Some(bal))
        }
        Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
        | Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            if error == "actNotFound" =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn query_account_xrp_drops(client: &dyn XrplRpcClient, address: &str) -> Result<u64, StewardError> {
    query_account_xrp_drops_if_exists(client, address)?.ok_or_else(|| {
        StewardError::Protocol(format!("account {address} not found on validated ledger"))
    })
}

fn query_account_balance_and_owners(
    client: &dyn XrplRpcClient,
    address: &str,
) -> Result<(u64, u64), StewardError> {
    let reply = client.rpc_call(
        "account_info",
        json!({ "account": address, "ledger_index": "validated" }),
    )?;
    let data = reply
        .get("account_data")
        .ok_or_else(|| StewardError::Protocol("account_info missing account_data".into()))?;
    let bal = data
        .get("Balance")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| StewardError::Protocol("account_info missing Balance".into()))?;
    let owners = data.get("OwnerCount").and_then(Value::as_u64).unwrap_or(0);
    Ok((bal, owners))
}

fn wait_for_validated_account(
    client: &dyn XrplRpcClient,
    address: &str,
    poll: Duration,
    max_polls: u32,
) -> Result<(), StewardError> {
    let attempts = max_polls.max(1);
    for idx in 0..attempts {
        if query_account_xrp_drops_if_exists(client, address)?.is_some() {
            return Ok(());
        }
        if idx + 1 < attempts {
            sleep_nonzero(poll);
        }
    }
    Err(StewardError::Protocol(format!(
        "faucet-funded account {address} did not appear on validated ledger within {attempts} polls"
    )))
}

fn query_fee_snapshot_rpc(client: &dyn XrplRpcClient) -> FeeSnapshot {
    client
        .rpc_call("fee", json!({}))
        .map(|reply| FeeSnapshot::from_fee_rpc(&reply))
        .unwrap_or_default()
}

fn query_validated_head_and_complete(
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
    Err(StewardError::Protocol(
        "server_info missing validated_ledger.seq".into(),
    ))
}

fn lookup_validated_tx_primary(
    client: &dyn XrplRpcClient,
    tx_hash: &str,
) -> Result<Option<(u64, String, Value)>, StewardError> {
    parse_validated_tx_lookup(client.rpc_call("tx", json!({ "transaction": tx_hash })))
}

fn lookup_validated_tx(
    client: &dyn XrplRpcClient,
    tx_hash: &str,
) -> Result<Option<(u64, String, Value)>, StewardError> {
    parse_validated_tx_lookup(client.lookup_tx(tx_hash))
}

fn parse_validated_tx_lookup(
    reply: Result<Value, StewardError>,
) -> Result<Option<(u64, String, Value)>, StewardError> {
    match reply {
        Ok(tx_reply) => {
            if tx_reply
                .get("validated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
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
                return Ok(Some((ledger_index, engine_result, meta)));
            }
            Ok(None)
        }
        Err(StewardError::Ledger(LedgerError::Rpc { ref error, .. }))
        | Err(StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }))
            if error == "txnNotFound" || error == "lgrNotFound" =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

enum WavePollOutcome {
    Validated {
        tx_hash: String,
        ledger_index: u64,
        engine_result: String,
    },
    ExpiredConfirmed,
}

fn poll_hashes_until_final(
    client: &dyn XrplRpcClient,
    candidates: &[String],
    excluded_reverted: &[String],
    submitted_a: u64,
    lls: u32,
    policy: SubmitPolicy,
) -> Result<WavePollOutcome, StewardError> {
    if !client.is_standalone() && !policy.poll_interval.is_zero() {
        std::thread::sleep(Duration::from_millis(1_000));
    }
    let max_polls = policy.max_polls_per_attempt.max(1);
    for poll_idx in 0..max_polls {
        for hash in candidates.iter().rev() {
            if excluded_reverted.iter().any(|ex| ex == hash) {
                continue;
            }
            if let Some((ledger_index, engine_result, _)) =
                lookup_validated_tx_primary(client, hash)?
            {
                return Ok(WavePollOutcome::Validated {
                    tx_hash: hash.clone(),
                    ledger_index,
                    engine_result,
                });
            }
        }
        let (val_seq, complete_ledgers) = query_validated_head_and_complete(client)?;
        if val_seq > u64::from(lls) {
            for hash in candidates.iter().rev() {
                if excluded_reverted.iter().any(|ex| ex == hash) {
                    continue;
                }
                if let Some((ledger_index, engine_result, _)) = lookup_validated_tx(client, hash)? {
                    return Ok(WavePollOutcome::Validated {
                        tx_hash: hash.clone(),
                        ledger_index,
                        engine_result,
                    });
                }
            }
            if complete_ledgers_covers(&complete_ledgers, submitted_a, u64::from(lls)) {
                return Ok(WavePollOutcome::ExpiredConfirmed);
            }
            return Err(StewardError::HistoryGap {
                start_ledger: submitted_a,
                end_ledger: u64::from(lls),
                complete_ledgers,
            });
        }
        if poll_idx + 1 < max_polls {
            sleep_nonzero(policy.poll_interval);
        }
    }
    Err(StewardError::Protocol(format!(
        "batch poll timed out before validated ledger passed LastLedgerSequence {lls}"
    )))
}

fn fetch_expanded_validated_ledger_txs(
    client: &dyn XrplRpcClient,
    ledger_index: u64,
) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    if ledger_index == 0 {
        return map;
    }
    let Ok(reply) = client.rpc_call(
        "ledger",
        json!({
            "ledger_index": ledger_index,
            "transactions": true,
            "expand": true
        }),
    ) else {
        return map;
    };
    if !reply
        .get("validated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return map;
    }
    let Some(txs) = reply
        .get("ledger")
        .and_then(|l| l.get("transactions"))
        .and_then(Value::as_array)
    else {
        return map;
    };
    for tx in txs {
        let Some(hash) = tx.get("hash").and_then(Value::as_str) else {
            continue;
        };
        let meta = tx
            .get("metaData")
            .or_else(|| tx.get("meta"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut normalized = tx.clone();
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert("validated".to_string(), Value::Bool(true));
            obj.insert("ledger_index".to_string(), Value::from(ledger_index));
            obj.insert("meta".to_string(), meta);
        }
        map.insert(hash.to_ascii_uppercase(), normalized);
    }
    map
}

fn verify_batch_inners_at_ledger(
    client: &dyn XrplRpcClient,
    outer_hash: &str,
    ledger_index: u64,
    inner_hashes: &[String],
    expanded_cache: &mut BTreeMap<u64, BTreeMap<String, Value>>,
) -> Result<Vec<VerifiedBatchInner>, StewardError> {
    if ledger_index > 0 && !expanded_cache.contains_key(&ledger_index) {
        let txs = fetch_expanded_validated_ledger_txs(client, ledger_index);
        expanded_cache.insert(ledger_index, txs);
    }
    let mut inners = Vec::with_capacity(inner_hashes.len());
    for inner_hash in inner_hashes {
        let cached = expanded_cache
            .get(&ledger_index)
            .and_then(|m| m.get(&inner_hash.to_ascii_uppercase()))
            .cloned();
        let inner_tx = match cached {
            Some(v) => v,
            None => match client
                .rpc_call("tx", json!({ "transaction": inner_hash }))
                .or_else(|_| client.lookup_tx(inner_hash))
            {
                Ok(v) => v,
                Err(err) => {
                    return Err(StewardError::BatchInnerFailed {
                        outer_hash: outer_hash.to_string(),
                        inner_hash: inner_hash.clone(),
                        detail: format!("inner tx lookup failed: {err}"),
                    });
                }
            },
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

fn count_distinct_extra(outer_addr: &str, inners: &[Value]) -> usize {
    let mut distinct = BTreeSet::<&str>::new();
    for inner in inners {
        if let Some(acct) = inner.get("Account").and_then(Value::as_str)
            && acct != outer_addr
        {
            distinct.insert(acct);
        }
    }
    distinct.len()
}

fn is_retryable_prelim(code: &str) -> bool {
    matches!(
        code,
        "telINSUF_FEE_P"
            | "telCAN_NOT_QUEUE"
            | "telCAN_NOT_QUEUE_FEE"
            | "telCAN_NOT_QUEUE_FULL"
            | "telCAN_NOT_QUEUE_BALANCE"
            | "telCAN_NOT_QUEUE_BLOCKED"
            | "terPRE_SEQ"
            | "terPRE_TICKET"
            | "tefPAST_SEQ"
            | "tefNO_TICKET"
            | "tefALREADY"
            | "tefMAX_LEDGER"
    )
}

fn sleep_nonzero(dur: Duration) {
    if !dur.is_zero() {
        std::thread::sleep(dur);
    }
}

fn normalize_lexical_or_canonical(path: &Path) -> Result<PathBuf, StewardError> {
    if path.exists() {
        return fs::canonicalize(path)
            .map_err(|e| StewardError::Protocol(format!("canonicalize path failed: {e}")));
    }
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if cur.exists() {
            let mut base = fs::canonicalize(cur).map_err(|e| {
                StewardError::Protocol(format!("canonicalize ancestor failed: {e}"))
            })?;
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return Ok(base);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return Ok(path.to_path_buf()),
        }
    }
}

fn path_is_within(candidate: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let c = candidate
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        let r = root
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        c == r || c.starts_with(&format!("{r}\\"))
    }
    #[cfg(not(windows))]
    {
        candidate == root || candidate.starts_with(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::payment_iou_json;
    use crate::steward::tests::ScriptedXrplNode;
    use league_core::UNIT_SCALE;
    use league_ledger::{TESTNET_REQUIRED_AMENDMENTS, escrow_condition};
    use league_standalone::STANDALONE_NETWORK_ID;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use xrpl::constants::CryptoAlgorithm;
    use xrpl::core::binarycodec::decode;
    use xrpl::wallet::Wallet;

    fn must<T, E: fmt::Display>(r: Result<T, E>, label: &str) -> T {
        r.unwrap_or_else(|e| panic!("{label}: {e}"))
    }

    fn fresh_ed25519_seed() -> String {
        let w = must(
            Wallet::create(Some(CryptoAlgorithm::ED25519)),
            "create ed25519 wallet",
        );
        w.seed.clone()
    }

    #[derive(Clone)]
    struct MockTestnetRpc {
        state: std::rc::Rc<RefCell<MockTestnetState>>,
    }

    struct MockTestnetState {
        validated_seq: u64,
        close_time: u64,
        auto_advance_close_step: u64,
        complete_ledgers: String,
        balances: BTreeMap<String, u64>,
        sequences: BTreeMap<String, u32>,
        tickets: BTreeMap<String, Vec<u32>>,
        lines: BTreeMap<String, Vec<Value>>,
        tx_store: BTreeMap<String, Value>,
        submit_override: VecDeque<String>,
        force_batch_inner_revert_once: bool,
        force_unvalidated_next_submits: usize,
        hide_tx_lookups_remaining: usize,
        force_outer_tec: Option<String>,
        saw_ledger_accept: bool,
        submitted_decoded: Vec<Value>,
        lookup_calls: usize,
    }

    impl MockTestnetRpc {
        fn new(treasury_addr: &str, treasury_drops: u64) -> Self {
            let mut balances = BTreeMap::new();
            let mut sequences = BTreeMap::new();
            balances.insert(treasury_addr.to_owned(), treasury_drops);
            sequences.insert(treasury_addr.to_owned(), 10);
            Self {
                state: std::rc::Rc::new(RefCell::new(MockTestnetState {
                    validated_seq: 100,
                    close_time: 800_000_000,
                    auto_advance_close_step: 4,
                    complete_ledgers: "1-999999".to_owned(),
                    balances,
                    sequences,
                    tickets: BTreeMap::new(),
                    lines: BTreeMap::new(),
                    tx_store: BTreeMap::new(),
                    submit_override: VecDeque::new(),
                    force_batch_inner_revert_once: false,
                    force_unvalidated_next_submits: 0,
                    hide_tx_lookups_remaining: 0,
                    force_outer_tec: None,
                    saw_ledger_accept: false,
                    submitted_decoded: Vec::new(),
                    lookup_calls: 0,
                })),
            }
        }

        fn set_account(&self, addr: &str, drops: u64, seq: u32, ticket_seqs: Vec<u32>) {
            let mut st = self.state.borrow_mut();
            st.balances.insert(addr.to_owned(), drops);
            st.sequences.insert(addr.to_owned(), seq);
            if !ticket_seqs.is_empty() {
                st.tickets.insert(addr.to_owned(), ticket_seqs);
            }
        }
    }

    impl Transport for MockTestnetRpc {
        fn post(&self, _url: &str, body: &Value) -> Result<Value, String> {
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = body
                .get("params")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut st = self.state.borrow_mut();

            match method {
                "ledger_accept" => {
                    st.saw_ledger_accept = true;
                    Err("ledger_accept MUST NEVER be called on live Testnet".to_owned())
                }
                "server_info" => {
                    st.validated_seq += 1;
                    st.close_time += st.auto_advance_close_step;
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": TESTNET_NETWORK_ID,
                                "complete_ledgers": st.complete_ledgers,
                                "validated_ledger": {
                                    "seq": st.validated_seq,
                                    "close_time": st.close_time,
                                    "close_time_resolution": 10,
                                    "close_flags": 0,
                                    "reserve_base_xrp": 1.0,
                                    "reserve_inc_xrp": 0.2
                                }
                            }
                        }
                    }))
                }
                "ledger" => {
                    st.validated_seq += 1;
                    st.close_time += st.auto_advance_close_step;
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "ledger_index": st.validated_seq,
                            "ledger": {
                                "ledger_index": st.validated_seq.to_string(),
                                "close_time": st.close_time,
                                "close_time_resolution": 10,
                                "close_flags": 0
                            }
                        }
                    }))
                }
                "feature" => {
                    let mut map = serde_json::Map::new();
                    for (i, name) in TESTNET_REQUIRED_AMENDMENTS.iter().enumerate() {
                        map.insert(
                            format!("{i:064X}"),
                            json!({ "name": name, "enabled": true, "supported": true }),
                        );
                    }
                    map.insert(
                        "FF".repeat(32),
                        json!({ "name": "Clawback", "enabled": false, "supported": true }),
                    );
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "features": Value::Object(map)
                        }
                    }))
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
                "account_info" => {
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let Some(&bal) = st.balances.get(acct) else {
                        return Ok(json!({
                            "result": { "error": "actNotFound", "status": "error" }
                        }));
                    };
                    let seq = st.sequences.get(acct).copied().unwrap_or(1);
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "account_data": {
                                "Account": acct,
                                "Balance": bal.to_string(),
                                "Sequence": seq,
                                "OwnerCount": 0
                            }
                        }
                    }))
                }
                "account_objects" => {
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let objs: Vec<Value> = st
                        .tickets
                        .get(acct)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|t| {
                            json!({
                                "LedgerEntryType": "Ticket",
                                "TicketSequence": t
                            })
                        })
                        .collect();
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "account_objects": objs
                        }
                    }))
                }
                "account_lines" => {
                    let acct = params
                        .get("account")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let all = st.lines.get(acct).cloned().unwrap_or_default();
                    let marker = params.get("marker").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if all.len() > 1 && marker == 0 {
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "validated": true,
                                "lines": vec![all[0].clone()],
                                "marker": 1
                            }
                        }))
                    } else {
                        let slice = if marker < all.len() {
                            all[marker..].to_vec()
                        } else {
                            Vec::new()
                        };
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "validated": true,
                                "lines": slice
                            }
                        }))
                    }
                }
                "submit" => {
                    let blob_hex = params
                        .get("tx_blob")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let raw_bytes = league_ledger::client::decode_hex(blob_hex)
                        .map_err(|e| format!("bad tx_blob: {e}"))?;
                    let hash = league_ledger::client::transaction_hash(&raw_bytes);
                    let decoded: Value =
                        decode(blob_hex).map_err(|e| format!("decode tx_blob failed: {e:?}"))?;
                    // Enforce XLS-38: NetworkID MUST be omitted for Testnet (network_id == 1)!
                    if decoded.get("NetworkID").is_some() {
                        return Ok(json!({
                            "result": {
                                "engine_result": "telNETWORK_ID_MAKES_TX_NON_CANONICAL"
                            }
                        }));
                    }
                    st.submitted_decoded.push(decoded.clone());

                    if let Some(prelim) = st.submit_override.pop_front() {
                        if prelim != "terQUEUED" {
                            return Ok(json!({ "result": { "engine_result": prelim } }));
                        }
                        if st.force_unvalidated_next_submits > 0 {
                            st.force_unvalidated_next_submits -= 1;
                            return Ok(json!({ "result": { "engine_result": "terQUEUED" } }));
                        }
                    } else if st.force_unvalidated_next_submits > 0 {
                        st.force_unvalidated_next_submits -= 1;
                        return Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }));
                    }

                    st.validated_seq += 1;
                    st.close_time += st.auto_advance_close_step;
                    let lgr = st.validated_seq;
                    let tx_type = decoded
                        .get("TransactionType")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown");
                    let acct = decoded
                        .get("Account")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let fee = decoded
                        .get("Fee")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(12);
                    if let Some(bal) = st.balances.get_mut(&acct) {
                        *bal = bal.saturating_sub(fee);
                    }
                    let seq_val = decoded
                        .get("Sequence")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(0);
                    if seq_val > 0 {
                        let entry = st.sequences.entry(acct.clone()).or_insert(1);
                        if *entry <= seq_val {
                            *entry = seq_val.saturating_add(1);
                        }
                    } else if let Some(tseq) = decoded
                        .get("TicketSequence")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        && let Some(pool) = st.tickets.get_mut(&acct)
                    {
                        pool.retain(|&t| t != tseq);
                    }

                    let outer_result = st
                        .force_outer_tec
                        .take()
                        .unwrap_or_else(|| "tesSUCCESS".to_owned());

                    if tx_type == "Payment"
                        && outer_result == "tesSUCCESS"
                        && let (Some(dest), Some(amt_str)) = (
                            decoded.get("Destination").and_then(Value::as_str),
                            decoded.get("Amount").and_then(Value::as_str),
                        )
                        && let Ok(drops) = amt_str.parse::<u64>()
                    {
                        if let Some(bal) = st.balances.get_mut(&acct) {
                            *bal = bal.saturating_sub(drops);
                        }
                        let dst_bal = st.balances.entry(dest.to_owned()).or_insert(0);
                        *dst_bal = dst_bal.saturating_add(drops);
                        st.sequences.entry(dest.to_owned()).or_insert(1);
                    }

                    if tx_type == "Batch" && outer_result == "tesSUCCESS" {
                        let revert_inners = st.force_batch_inner_revert_once;
                        st.force_batch_inner_revert_once = false;
                        if !revert_inners
                            && let Some(raw_txs) =
                                decoded.get("RawTransactions").and_then(Value::as_array)
                        {
                            for wrapper in raw_txs {
                                let Some(inner) = wrapper.get("RawTransaction") else {
                                    continue;
                                };
                                let inner_hex = xrpl::core::binarycodec::encode(inner)
                                    .map_err(|e| format!("encode inner: {e:?}"))?;
                                let inner_bytes = league_ledger::client::decode_hex(&inner_hex)
                                    .map_err(|e| format!("decode inner hex: {e}"))?;
                                let inner_hash =
                                    league_ledger::client::transaction_hash(&inner_bytes);
                                let inner_acct = inner
                                    .get("Account")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let inner_seq = inner
                                    .get("Sequence")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| u32::try_from(n).ok())
                                    .unwrap_or(0);
                                if inner_seq > 0 {
                                    let entry = st.sequences.entry(inner_acct.clone()).or_insert(1);
                                    if *entry <= inner_seq {
                                        *entry = inner_seq.saturating_add(1);
                                    }
                                } else if let Some(tseq) = inner
                                    .get("TicketSequence")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| u32::try_from(n).ok())
                                    && let Some(pool) = st.tickets.get_mut(&inner_acct)
                                {
                                    pool.retain(|&t| t != tseq);
                                }
                                st.tx_store.insert(
                                    inner_hash.clone(),
                                    json!({
                                        "status": "success",
                                        "validated": true,
                                        "ledger_index": lgr,
                                        "hash": inner_hash,
                                        "ParentBatchID": hash,
                                        "tx_json": inner,
                                        "meta": {
                                            "TransactionResult": "tesSUCCESS"
                                        }
                                    }),
                                );
                            }
                        }
                    }

                    st.tx_store.insert(
                        hash.clone(),
                        json!({
                            "status": "success",
                            "validated": true,
                            "ledger_index": lgr,
                            "hash": hash,
                            "tx_json": decoded,
                            "meta": {
                                "TransactionResult": outer_result
                            }
                        }),
                    );
                    Ok(json!({
                        "result": {
                            "engine_result": "tesSUCCESS",
                            "tx_json": { "hash": hash }
                        }
                    }))
                }
                "tx" => {
                    st.lookup_calls += 1;
                    if st.hide_tx_lookups_remaining > 0 {
                        st.hide_tx_lookups_remaining -= 1;
                        return Ok(json!({
                            "result": { "error": "txnNotFound", "status": "error" }
                        }));
                    }
                    let hash = params
                        .get("transaction")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(found) = st.tx_store.get(hash).cloned() {
                        Ok(json!({ "result": found }))
                    } else {
                        Ok(json!({
                            "result": { "error": "txnNotFound", "status": "error" }
                        }))
                    }
                }
                other => Err(format!("unexpected mock Testnet RPC method `{other}`")),
            }
        }
    }

    struct ScriptedFaucet {
        responses: RefCell<VecDeque<Result<FaucetHttpResponse, String>>>,
        rpc: MockTestnetRpc,
    }

    impl ScriptedFaucet {
        fn new(rpc: MockTestnetRpc, responses: Vec<Result<FaucetHttpResponse, String>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                rpc,
            }
        }

        fn ok_grant(seed: &str, amount_xrp: u64) -> Result<FaucetHttpResponse, String> {
            let acc = must(StandAloneAccount::from_ed25519_seed(seed), "seed");
            let val = json!({
                "account": {
                    "xAddress": acc.address(),
                    "classicAddress": acc.address(),
                    "secret": seed
                },
                "amount": amount_xrp
            });
            Ok(FaucetHttpResponse {
                status: 200,
                retry_after_secs: None,
                body_text: val.to_string(),
                body_json: Some(val),
            })
        }
    }

    impl FaucetTransport for ScriptedFaucet {
        fn post_faucet(&self, _faucet_url: &str) -> Result<FaucetHttpResponse, String> {
            let next = self
                .responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("faucet queue exhausted".to_owned()));
            if let Ok(ref resp) = next
                && resp.status == 200
                && let Some(ref val) = resp.body_json
                && let Some(addr) = val
                    .get("account")
                    .and_then(|a| a.get("classicAddress"))
                    .and_then(Value::as_str)
            {
                let xrp = val.get("amount").and_then(Value::as_u64).unwrap_or(100);
                self.rpc
                    .set_account(addr, xrp.saturating_mul(DROPS_PER_XRP), 1, Vec::new());
            }
            next
        }
    }

    #[test]
    fn standalone_ledger_client_impl_covers_all_trait_methods_and_error_guards() {
        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "standalone client",
        );

        assert_eq!(client.network_id(), STANDALONE_NETWORK_ID);
        assert!(client.is_standalone());
        assert!(!must(client.verify_boot_amendments(), "amendments").is_empty());
        assert_eq!(
            client.bootstrap_funding_drops(StewardAccountRole::Steward),
            STANDALONE_BOOTSTRAP_FUNDING_DROPS
        );
        assert_eq!(
            client.phoenix_funding_drops(StewardAccountRole::Seat),
            STANDALONE_PHOENIX_FUNDING_DROPS
        );

        let (seq0, close0) = must(client.validated_close_time(), "close0");
        must(client.advance_ledger_if_standalone(), "advance");
        let (seq1, close1) = must(client.validated_close_time(), "close1");
        assert!(seq1 > seq0);
        let (_, close_waited) = must(client.wait_until_close_time(close1 + 10), "wait close");
        assert!(close_waited >= close1 + 10);
        assert!(
            client
                .wait_until_close_time(close_waited + 10_000_000)
                .is_err()
        );

        let genesis = must(client.funding_source_account(), "genesis");
        assert_eq!(genesis.address(), "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        let (a1, _h1) = must(client.fund_new_account(20 * DROPS_PER_XRP), "fund new");
        let a2 = must(StandAloneAccount::generate_ed25519(), "gen a2");
        let _h2 = must(
            client.fund_existing_account(a2.address(), 15 * DROPS_PER_XRP),
            "fund existing",
        );
        assert!(must(client.account_sequence(a1.address()), "seq a1") >= 1);
        assert!(must(client.fee_drops(), "fee") >= 10);
        assert!(must(client.account_lines(a1.address()), "lines").is_empty());

        // Single raw signed tx + wave raw tx + batch + batch wave.
        let (h_raw, rep_raw) = must(
            client.submit_raw_signed_tx(
                &a1,
                json!({
                    "TransactionType": "Payment",
                    "Account": a1.address(),
                    "Destination": a2.address(),
                    "Amount": "1000"
                }),
                None,
                None,
                true,
            ),
            "raw tx",
        );
        assert!(!h_raw.is_empty());
        assert_eq!(rep_raw["validated"], Value::Bool(true));

        let wave_res = must(
            client.submit_raw_tx_wave(vec![WaveTxItem {
                signer: &a1,
                tx_json: json!({
                    "TransactionType": "Payment",
                    "Account": a1.address(),
                    "Destination": a2.address(),
                    "Amount": "1000"
                }),
                fee_floor_drops: None,
                ticket_sequence: None,
                require_tes_success: true,
            }]),
            "raw wave",
        );
        assert_eq!(wave_res.len(), 1);

        let reg = must(StandAloneAccount::generate_ed25519(), "reg");
        let _ = must(
            client.fund_existing_account(reg.address(), 10 * DROPS_PER_XRP),
            "fund reg",
        );
        let _ = must(
            crate::codec::submit_delegate_set(
                &client,
                &a1,
                &reg,
                crate::codec::REGENT_DELEGATE_PERMISSIONS,
            ),
            "delegate set",
        );
        let (h_del, del_res) = must(
            client.submit_regent_delegated_tx(
                a1.address(),
                &reg,
                json!({
                    "TransactionType": "OfferCancel",
                    "Account": a1.address(),
                    "Delegate": reg.address(),
                    "OfferSequence": 999
                }),
                None,
                None,
                false,
            ),
            "regent delegated",
        );
        assert!(!h_del.is_empty());
        assert_eq!(del_res["validated"], Value::Bool(true));

        let batch_legs = vec![
            json!({
                "TransactionType": "Payment",
                "Account": a1.address(),
                "Destination": a2.address(),
                "Amount": "500"
            }),
            json!({
                "TransactionType": "Payment",
                "Account": a1.address(),
                "Destination": a2.address(),
                "Amount": "600"
            }),
        ];
        let bres = must(
            client.submit_batch_all_or_nothing(&a1, batch_legs.clone(), &[], None, None, None),
            "batch standalone",
        );
        assert_eq!(bres.inners.len(), 2);

        let mut outer_tp = TicketPool::default();
        let mut inner_tps = BTreeMap::new();
        let bw = must(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &a1,
                    inner_templates: batch_legs,
                    extra_signers: Vec::new(),
                }],
                &mut outer_tp,
                &mut inner_tps,
            ),
            "batch wave standalone",
        );
        assert_eq!(bw.len(), 1);
        assert_eq!(close0, close0);
    }

    #[test]
    fn testnet_ledger_client_submits_raw_escrow_regent_and_sequence_and_ticket_batches() {
        let treasury_seed = fresh_ed25519_seed();
        let treasury = must(
            StandAloneAccount::from_ed25519_seed(&treasury_seed),
            "treasury",
        );
        let seat1 = must(StandAloneAccount::generate_ed25519(), "seat1");
        let regent = must(StandAloneAccount::generate_ed25519(), "regent");

        let rpc = MockTestnetRpc::new(treasury.address(), 500 * DROPS_PER_XRP);
        rpc.set_account(
            treasury.address(),
            500 * DROPS_PER_XRP,
            10,
            vec![100, 101, 102, 103, 104, 105, 106, 107, 108, 109],
        );
        rpc.set_account(
            seat1.address(),
            50 * DROPS_PER_XRP,
            5,
            vec![200, 201, 202, 203],
        );
        rpc.set_account(regent.address(), 10 * DROPS_PER_XRP, 2, Vec::new());
        rpc.state.borrow_mut().lines.insert(
            seat1.address().to_owned(),
            vec![
                json!({ "account": treasury.address(), "currency": "CRED", "balance": "100", "limit": "1000000" }),
                json!({ "account": treasury.address(), "currency": "R00", "balance": "12.5", "limit": "1000000" }),
            ],
        );

        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET),
            "connect mock testnet",
        );
        let fast_policy = SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_attempts: 4,
            ..SubmitPolicy::default()
        };
        let funding_cfg = TestnetFundingConfig {
            close_time_poll_interval: Duration::ZERO,
            close_time_max_polls: 6,
            ..TestnetFundingConfig::default()
        };
        assert_eq!(
            funding_cfg.steward_drops,
            DEFAULT_TESTNET_STEWARD_FUNDING_DROPS
        );
        assert_eq!(funding_cfg.seat_drops, DEFAULT_TESTNET_SEAT_FUNDING_DROPS);
        assert_eq!(
            funding_cfg.regent_drops,
            DEFAULT_TESTNET_REGENT_FUNDING_DROPS
        );

        let client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            fast_policy,
            funding_cfg,
        );
        assert!(format!("{client:?}").contains(treasury.address()));
        assert!(!format!("{client:?}").contains(&treasury_seed));
        assert_eq!(client.network_id(), TESTNET_NETWORK_ID);
        assert!(!client.is_standalone());
        assert_eq!(client.treasury().address(), treasury.address());
        assert!(client.testnet().validated_ledger_status().is_ok());
        assert_eq!(client.submitter().policy, fast_policy);
        assert_eq!(client.funding_config(), funding_cfg);
        must(client.advance_ledger_if_standalone(), "noop advance");
        assert_eq!(
            must(client.verify_boot_amendments(), "amendments").len(),
            TESTNET_REQUIRED_AMENDMENTS.len()
        );
        assert_eq!(
            client.bootstrap_funding_drops(StewardAccountRole::Steward),
            DEFAULT_TESTNET_STEWARD_FUNDING_DROPS
        );
        assert_eq!(
            client.phoenix_funding_drops(StewardAccountRole::Regent),
            DEFAULT_TESTNET_REGENT_FUNDING_DROPS
        );
        assert_eq!(
            must(client.funding_source_account(), "funder").address(),
            treasury.address()
        );
        assert!(must(client.treasury_balance_drops(), "bal") > 400 * DROPS_PER_XRP);
        assert!(must(client.fee_drops(), "fee") >= 10);

        // Paginated account_lines across 2 pages!
        let lines = must(client.account_lines(seat1.address()), "paginated lines");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].currency, "CRED");
        assert_eq!(lines[1].currency, "R00");

        // wait_until_close_time polls consensus close_time without ever calling ledger_accept!
        let (_, c0) = must(client.validated_close_time(), "close0");
        let (_, c1) = must(client.wait_until_close_time(c0 + 8), "wait close");
        assert!(c1 >= c0 + 8);
        assert!(!rpc.state.borrow().saw_ledger_accept);

        // Stalled close_time must fail cleanly with timeout!
        rpc.state.borrow_mut().auto_advance_close_step = 0;
        let stalled_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            funding_cfg,
        );
        assert!(stalled_client.wait_until_close_time(c1 + 50).is_err());
        rpc.state.borrow_mut().auto_advance_close_step = 4;

        // Fund new + existing account from Master Treasury!
        let (funded_new, h_new) = must(
            client.fund_new_account(5 * DROPS_PER_XRP),
            "fund new from treasury",
        );
        assert!(!h_new.is_empty());
        assert_eq!(
            must(client.account_sequence(funded_new.address()), "new seq"),
            1
        );
        let h_ex = must(
            client.fund_existing_account(funded_new.address(), 2 * DROPS_PER_XRP),
            "top up existing",
        );
        assert!(!h_ex.is_empty());

        // DER-sized EscrowFinish fee floor check + Regent delegated routing check!
        let preimage = [0x42u8; 32];
        let (cond_hex, ful_hex) = escrow_condition(&preimage);
        let expected_base =
            escrow_finish_base_drops_for_fulfillment((ful_hex.len() / 2) as u64, 10);
        let (h_ef, _) = must(
            client.submit_raw_signed_tx(
                &seat1,
                json!({
                    "TransactionType": "EscrowFinish",
                    "Account": seat1.address(),
                    "Owner": seat1.address(),
                    "OfferSequence": 1,
                    "Condition": cond_hex,
                    "Fulfillment": ful_hex
                }),
                None,
                Some(200),
                true,
            ),
            "escrow finish",
        );
        assert!(!h_ef.is_empty());
        let last_ef = rpc
            .state
            .borrow()
            .submitted_decoded
            .last()
            .cloned()
            .unwrap_or(Value::Null);
        let ef_fee = last_ef["Fee"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        assert!(
            ef_fee >= expected_base,
            "EscrowFinish fee {ef_fee} must be >= DER base {expected_base}"
        );

        // Delegated Regent tx routed via submit_raw_signed_tx (must apply >= 1.25x fee floor!).
        let (h_del, _) = must(
            client.submit_raw_signed_tx(
                &regent,
                json!({
                    "TransactionType": "OfferCancel",
                    "Account": seat1.address(),
                    "Delegate": regent.address(),
                    "OfferSequence": 99
                }),
                None,
                None,
                true,
            ),
            "delegated via raw",
        );
        assert!(!h_del.is_empty());
        // Disallowed Regent tx type (Payment) must be rejected with RegentPolicyViolation!
        assert!(matches!(
            client.submit_regent_delegated_tx(
                seat1.address(),
                &regent,
                json!({
                    "TransactionType": "Payment",
                    "Account": seat1.address(),
                    "Delegate": regent.address(),
                    "Destination": treasury.address(),
                    "Amount": "100"
                }),
                None,
                None,
                true,
            ),
            Err(StewardError::RegentPolicyViolation(_))
        ));

        // Ticketed BatchV1_1 via submit_batch_all_or_nothing!
        let mut st_pool = TicketPool::default();
        must(
            st_pool.refresh_from_ledger(&client, treasury.address()),
            "refresh st pool",
        );
        let mut inner_pools = BTreeMap::new();
        let cred_cur = must(
            crate::amount::asset_currency_code(league_core::AssetId::Cred),
            "cred currency",
        );
        let legs = vec![
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "leg1",
            ),
            must(
                payment_iou_json(
                    treasury.address(),
                    funded_new.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "leg2",
            ),
        ];
        let b_ticket = must(
            client.submit_batch_all_or_nothing(
                &treasury,
                legs.clone(),
                &[],
                None,
                Some(&mut st_pool),
                Some(&mut inner_pools),
            ),
            "ticketed batch",
        );
        assert_eq!(b_ticket.inners.len(), 2);

        // Sequence-based BatchV1_1 fallback (None ticket pools):
        // (a) outer tesSUCCESS / inner revert -> retries & succeeds!
        rpc.state.borrow_mut().force_batch_inner_revert_once = true;
        let b_seq_rev = must(
            client.submit_batch_all_or_nothing(&treasury, legs.clone(), &[], None, None, None),
            "seq batch revert recovery",
        );
        assert_eq!(b_seq_rev.inners.len(), 2);

        // (b) Expiry (unvalidated) + continuous complete_ledgers -> retries & succeeds!
        rpc.state.borrow_mut().force_unvalidated_next_submits = 1;
        let b_seq_exp = must(
            client.submit_batch_all_or_nothing(&treasury, legs.clone(), &[], None, None, None),
            "seq batch expiry retry",
        );
        assert_eq!(b_seq_exp.inners.len(), 2);

        // (c) Expiry + gapped complete_ledgers -> HistoryGap!
        rpc.state.borrow_mut().force_unvalidated_next_submits = 1;
        rpc.state.borrow_mut().complete_ledgers = "1-50".to_owned();
        assert!(matches!(
            client.submit_batch_all_or_nothing(&treasury, legs.clone(), &[], None, None, None),
            Err(StewardError::HistoryGap { .. })
        ));
        rpc.state.borrow_mut().complete_ledgers = "1-999999".to_owned();

        // (d) Permanent outer tec* error + invalid leg count error!
        rpc.state.borrow_mut().force_outer_tec = Some("tecINSUFFICIENT_RESERVE".to_owned());
        assert!(
            client
                .submit_batch_all_or_nothing(&treasury, legs.clone(), &[], None, None, None)
                .is_err()
        );
        assert!(
            client
                .submit_batch_all_or_nothing(
                    &treasury,
                    vec![legs[0].clone()],
                    &[],
                    None,
                    None,
                    None
                )
                .is_err()
        );
        assert!(!rpc.state.borrow().saw_ledger_accept);
    }

    #[test]
    fn testnet_ledger_client_waves_handle_chunks_fallbacks_reverts_and_history_gaps() {
        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let seat1 = must(StandAloneAccount::generate_ed25519(), "seat1");
        let regent = must(StandAloneAccount::generate_ed25519(), "regent");
        let rpc = MockTestnetRpc::new(treasury.address(), 500 * DROPS_PER_XRP);
        let tickets: Vec<u32> = (300..360).collect();
        rpc.set_account(treasury.address(), 500 * DROPS_PER_XRP, 20, tickets);
        rpc.set_account(seat1.address(), 50 * DROPS_PER_XRP, 5, vec![400, 401, 402]);
        rpc.set_account(regent.address(), 10 * DROPS_PER_XRP, 2, Vec::new());

        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET),
            "connect",
        );
        let client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_attempts: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig::default(),
        );

        // Empty + 1-item wave fast paths.
        assert!(must(client.submit_raw_tx_wave(Vec::new()), "empty raw").is_empty());
        let one = must(
            client.submit_raw_tx_wave(vec![WaveTxItem {
                signer: &treasury,
                tx_json: json!({
                    "TransactionType": "Payment",
                    "Account": treasury.address(),
                    "Destination": seat1.address(),
                    "Amount": "1000"
                }),
                fee_floor_drops: None,
                ticket_sequence: None,
                require_tes_success: true,
            }]),
            "single raw",
        );
        assert_eq!(one.len(), 1);

        // Multi-chunk wave (> MAX_WAVE_CHUNK_SIZE = 8 -> 10 items across 2 chunks) including:
        // sequential same-signer items, a Delegate item routed via fallback, and a retryable prelim!
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("telINSUF_FEE_P".to_owned());
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("terQUEUED".to_owned());
        let mut wave_items = Vec::new();
        for i in 0..9_u64 {
            wave_items.push(WaveTxItem {
                signer: &treasury,
                tx_json: json!({
                    "TransactionType": "Payment",
                    "Account": treasury.address(),
                    "Destination": seat1.address(),
                    "Amount": (1000 + i).to_string()
                }),
                fee_floor_drops: None,
                ticket_sequence: None,
                require_tes_success: true,
            });
        }
        wave_items.push(WaveTxItem {
            signer: &regent,
            tx_json: json!({
                "TransactionType": "OfferCancel",
                "Account": seat1.address(),
                "Delegate": regent.address(),
                "OfferSequence": 77
            }),
            fee_floor_drops: None,
            ticket_sequence: None,
            require_tes_success: true,
        });
        let multi_res = must(
            client.submit_raw_tx_wave(wave_items),
            "multi-chunk raw wave",
        );
        assert_eq!(multi_res.len(), 10);

        // Raw wave expiry fallback (continuous complete_ledgers) + HistoryGap error + permanent error.
        rpc.state.borrow_mut().force_unvalidated_next_submits = 1;
        let exp_ok = must(
            client.submit_raw_tx_wave(vec![
                WaveTxItem {
                    signer: &treasury,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": treasury.address(),
                        "Destination": seat1.address(),
                        "Amount": "1001"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
                WaveTxItem {
                    signer: &seat1,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": seat1.address(),
                        "Destination": treasury.address(),
                        "Amount": "1002"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: Some(400),
                    require_tes_success: true,
                },
            ]),
            "raw wave expiry fallback",
        );
        assert_eq!(exp_ok.len(), 2);

        rpc.state.borrow_mut().force_unvalidated_next_submits = 2;
        rpc.state.borrow_mut().complete_ledgers = "1-20".to_owned();
        assert!(matches!(
            client.submit_raw_tx_wave(vec![
                WaveTxItem {
                    signer: &treasury,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": treasury.address(),
                        "Destination": seat1.address(),
                        "Amount": "1003"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
                WaveTxItem {
                    signer: &seat1,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": seat1.address(),
                        "Destination": treasury.address(),
                        "Amount": "1004"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
            ]),
            Err(StewardError::HistoryGap { .. })
        ));
        rpc.state.borrow_mut().complete_ledgers = "1-999999".to_owned();

        // Batch wave: empty, multi-batch chunk, inner-revert ticket preservation, expiry fallback, HistoryGap!
        let mut outer_tp = TicketPool::default();
        must(
            outer_tp.refresh_from_ledger(&client, treasury.address()),
            "refresh outer",
        );
        let mut inner_tps = BTreeMap::new();
        assert!(
            must(
                client.submit_batch_wave(Vec::new(), &mut outer_tp, &mut inner_tps),
                "empty batch wave"
            )
            .is_empty()
        );

        let cred_cur = must(
            crate::amount::asset_currency_code(league_core::AssetId::Cred),
            "cred currency",
        );
        let make_legs = || {
            vec![
                must(
                    payment_iou_json(
                        treasury.address(),
                        seat1.address(),
                        treasury.address(),
                        &cred_cur,
                        UNIT_SCALE,
                    ),
                    "l1",
                ),
                must(
                    payment_iou_json(
                        treasury.address(),
                        seat1.address(),
                        treasury.address(),
                        &cred_cur,
                        2 * UNIT_SCALE,
                    ),
                    "l2",
                ),
            ]
        };
        rpc.state.borrow_mut().force_batch_inner_revert_once = true;
        let bw_ok = must(
            client.submit_batch_wave(
                vec![
                    WaveBatchItem {
                        outer_signer: &treasury,
                        inner_templates: make_legs(),
                        extra_signers: Vec::new(),
                    },
                    WaveBatchItem {
                        outer_signer: &treasury,
                        inner_templates: make_legs(),
                        extra_signers: Vec::new(),
                    },
                ],
                &mut outer_tp,
                &mut inner_tps,
            ),
            "batch wave with inner revert recovery",
        );
        assert_eq!(bw_ok.len(), 2);
        assert_eq!(bw_ok[0].inners.len(), 2);
        assert_eq!(bw_ok[1].inners.len(), 2);

        // Batch wave expiry fallback + HistoryGap check!
        rpc.state.borrow_mut().force_unvalidated_next_submits = 1;
        let bw_exp = must(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: make_legs(),
                    extra_signers: Vec::new(),
                }],
                &mut outer_tp,
                &mut inner_tps,
            ),
            "batch wave expiry fallback",
        );
        assert_eq!(bw_exp.len(), 1);

        rpc.state.borrow_mut().force_unvalidated_next_submits = 1;
        rpc.state.borrow_mut().complete_ledgers = "1-20".to_owned();
        assert!(matches!(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: make_legs(),
                    extra_signers: Vec::new(),
                }],
                &mut outer_tp,
                &mut inner_tps,
            ),
            Err(StewardError::HistoryGap { .. })
        ));
        assert!(!rpc.state.borrow().saw_ledger_accept);
    }

    #[test]
    fn treasury_key_file_guards_faucet_transport_and_prewarm_with_429_backoff() {
        let root = std::env::temp_dir().join(format!(
            "ml_ledger_client_treasury_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let forbidden_repo = root.join("repo");
        let allowed_tmp = root.join("external_tmp");
        must(fs::create_dir_all(&forbidden_repo), "mkdir repo");
        must(fs::create_dir_all(&allowed_tmp), "mkdir tmp");

        let seed = fresh_ed25519_seed();
        let key = must(TestnetTreasuryKey::from_ed25519_seed(&seed), "treasury key");
        let dbg = format!("{key:?}");
        assert!(dbg.contains(key.address()));
        assert!(!dbg.contains(&seed));
        assert_eq!(key.account().address(), key.address());

        // Path containment guards: reject inside forbidden repo, allow outside!
        let inside_path = forbidden_repo.join("sub").join("treasury.json");
        assert!(
            validate_treasury_file_outside_dirs(&inside_path, &[forbidden_repo.as_path()]).is_err()
        );
        let outside_path = allowed_tmp.join("treasury.json");
        assert!(
            must(
                load_ephemeral_treasury(&outside_path, &[forbidden_repo.as_path()]),
                "load missing"
            )
            .is_none()
        );
        must(
            save_ephemeral_treasury(&outside_path, &[forbidden_repo.as_path()], &key),
            "save treasury",
        );
        let loaded = must(
            load_ephemeral_treasury(&outside_path, &[forbidden_repo.as_path()]),
            "load saved",
        )
        .unwrap_or_else(|| panic!("expected Some(key)"));
        assert_eq!(loaded.address(), key.address());

        // Reject wrong network_id or mismatched address in disk file!
        let bad_net = allowed_tmp.join("bad_net.json");
        must(
            fs::write(
                &bad_net,
                json!({ "network_id": 0, "address": key.address(), "seed": seed }).to_string(),
            ),
            "write bad net",
        );
        assert!(load_ephemeral_treasury(&bad_net, &[forbidden_repo.as_path()]).is_err());

        let bad_addr = allowed_tmp.join("bad_addr.json");
        must(
            fs::write(
                &bad_addr,
                json!({ "network_id": 1, "address": "rWrongAddress1111111111111111", "seed": seed })
                    .to_string(),
            ),
            "write bad addr",
        );
        assert!(load_ephemeral_treasury(&bad_addr, &[forbidden_repo.as_path()]).is_err());

        // UreqFaucetTransport enforces https_only(true) and reads Retry-After over loopback HTTP!
        let https_only = UreqFaucetTransport::new();
        assert!(https_only.post_faucet("http://127.0.0.1:1/faucet").is_err());

        let listener = must(TcpListener::bind("127.0.0.1:0"), "bind loopback faucet");
        let port = must(listener.local_addr(), "local addr").port();
        let server_handle = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 512];
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") && req_buf.len() >= 100 {
                            break;
                        }
                    }
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"rate\":true}\n";
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = stream.read(&mut chunk);
                }
            }
        });
        let http_test_transport = UreqFaucetTransport::new_allow_http_for_loopback_test();
        let faucet_resp = must(
            http_test_transport.post_faucet(&format!("http://127.0.0.1:{port}/accounts")),
            "loopback faucet response",
        );
        let faucet_resp_2 = must(
            http_test_transport.post_faucet(&format!("http://127.0.0.1:{port}/accounts")),
            "loopback faucet second pooled response",
        );
        let _ = server_handle.join();
        assert_eq!(faucet_resp.status, 429);
        assert_eq!(faucet_resp.retry_after_secs, Some(5));
        assert_eq!(faucet_resp_2.status, 429);
        assert_eq!(faucet_resp_2.retry_after_secs, Some(5));

        // prewarm_testnet_treasury: fresh master + 3 donors with 429 Retry-After + 429 fallback + 503!
        let s_master = fresh_ed25519_seed();
        let s_d1 = fresh_ed25519_seed();
        let s_d2 = fresh_ed25519_seed();
        let s_d3 = fresh_ed25519_seed();
        let rpc = MockTestnetRpc::new("rUnrelated000000000000000000000", 0);
        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET),
            "mock testnet",
        );
        let faucet = ScriptedFaucet::new(
            rpc.clone(),
            vec![
                Ok(FaucetHttpResponse {
                    status: 429,
                    retry_after_secs: Some(0),
                    body_json: None,
                    body_text: "slow down".to_owned(),
                }),
                ScriptedFaucet::ok_grant(&s_master, 100),
                Ok(FaucetHttpResponse {
                    status: 429,
                    retry_after_secs: None,
                    body_json: None,
                    body_text: "rate limited".to_owned(),
                }),
                ScriptedFaucet::ok_grant(&s_d1, 100),
                Ok(FaucetHttpResponse {
                    status: 503,
                    retry_after_secs: None,
                    body_json: None,
                    body_text: "busy".to_owned(),
                }),
                ScriptedFaucet::ok_grant(&s_d2, 100),
                ScriptedFaucet::ok_grant(&s_d3, 100),
            ],
        );
        let fast_submit = SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_attempts: 3,
            ..SubmitPolicy::default()
        };
        let prewarm_policy = TreasuryPrewarmPolicy {
            target_xrp_drops: 380 * DROPS_PER_XRP,
            max_faucet_calls: 6,
            max_retries_per_grant: 4,
            inter_call_delay: Duration::ZERO,
            fallback_rate_limit_backoff: Duration::ZERO,
            max_retry_after_secs: 1,
            account_wait_poll: Duration::ZERO,
            account_wait_max_polls: 3,
            ..TreasuryPrewarmPolicy::default()
        };
        let (warm_key, rep) = must(
            prewarm_testnet_treasury(&testnet, &faucet, fast_submit, None, &prewarm_policy),
            "prewarm fresh",
        );
        assert!(!rep.reused_existing_treasury);
        assert_eq!(rep.faucet_calls, 4);
        assert_eq!(rep.donors_swept, 3);
        assert_eq!(rep.rate_limit_retries, 3);
        assert!(rep.final_balance_drops >= 380 * DROPS_PER_XRP);

        // Reuse existing live treasury without any faucet calls!
        let empty_faucet = ScriptedFaucet::new(rpc.clone(), Vec::new());
        let (_reused_key, rep_reuse) = must(
            prewarm_testnet_treasury(
                &testnet,
                &empty_faucet,
                fast_submit,
                Some(warm_key),
                &prewarm_policy,
            ),
            "reuse live treasury",
        );
        assert!(rep_reuse.reused_existing_treasury);
        assert_eq!(rep_reuse.faucet_calls, 0);

        // Wiped existing treasury (actNotFound) -> automatically replaced!
        let wiped_key = must(
            TestnetTreasuryKey::from_ed25519_seed(&fresh_ed25519_seed()),
            "wiped key",
        );
        let replacement_seed = fresh_ed25519_seed();
        let replace_faucet = ScriptedFaucet::new(
            rpc.clone(),
            vec![ScriptedFaucet::ok_grant(&replacement_seed, 450)],
        );
        let (_rep_key, rep_replaced) = must(
            prewarm_testnet_treasury(
                &testnet,
                &replace_faucet,
                fast_submit,
                Some(wiped_key),
                &prewarm_policy,
            ),
            "replace wiped treasury",
        );
        assert!(!rep_replaced.reused_existing_treasury);
        assert_eq!(rep_replaced.faucet_calls, 1);

        // Fatal HTTP 400 and insufficient faucet cap both error cleanly!
        let bad_faucet = ScriptedFaucet::new(
            rpc.clone(),
            vec![Ok(FaucetHttpResponse {
                status: 400,
                retry_after_secs: None,
                body_json: None,
                body_text: "bad request".to_owned(),
            })],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &bad_faucet, fast_submit, None, &prewarm_policy)
                .is_err()
        );
        let short_faucet = ScriptedFaucet::new(
            rpc,
            vec![ScriptedFaucet::ok_grant(&fresh_ed25519_seed(), 100)],
        );
        let tiny_cap = TreasuryPrewarmPolicy {
            max_faucet_calls: 1,
            ..prewarm_policy
        };
        assert!(
            prewarm_testnet_treasury(&testnet, &short_faucet, fast_submit, None, &tiny_cap)
                .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn testnet_ledger_client_edge_branches_and_faucet_error_paths() {
        let treasury_seed = fresh_ed25519_seed();
        let treasury_key = must(
            TestnetTreasuryKey::from_ed25519_seed(&treasury_seed),
            "treasury key",
        );
        let treasury = must(treasury_key.clone_account(), "clone account");
        let seat1 = must(StandAloneAccount::generate_ed25519(), "seat1");
        let regent = must(StandAloneAccount::generate_ed25519(), "regent");

        let rpc = MockTestnetRpc::new(treasury.address(), 500 * DROPS_PER_XRP);
        rpc.set_account(
            treasury.address(),
            500 * DROPS_PER_XRP,
            10,
            (500..520).collect(),
        );
        rpc.set_account(seat1.address(), 50 * DROPS_PER_XRP, 5, vec![600, 601, 602]);
        rpc.set_account(regent.address(), 10 * DROPS_PER_XRP, 2, vec![700, 701]);

        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://mock.testnet.invalid", TESTNET_FAUCET),
            "mock testnet",
        );

        // Exercise TestnetLedgerClient::new, treasury_address, and UreqFaucetTransport::default.
        let default_client =
            TestnetLedgerClient::new(&testnet, must(treasury.clone_ed25519(), "clone"));
        assert_eq!(default_client.treasury_address(), treasury.address());
        let _default_faucet = UreqFaucetTransport::default();

        let client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_attempts: 3,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        // Delegated Regent tx with explicit fee_floor + ticket_sequence + require_tes_success = false!
        let (h_del, del_rep) = must(
            client.submit_regent_delegated_tx(
                seat1.address(),
                &regent,
                json!({
                    "TransactionType": "OfferCancel",
                    "Account": seat1.address(),
                    "Delegate": regent.address(),
                    "OfferSequence": 11
                }),
                Some(50),
                Some(700),
                false,
            ),
            "delegated custom floor",
        );
        assert!(!h_del.is_empty());
        assert_eq!(del_rep["validated"], Value::Bool(true));

        // Delegated tx with non-object JSON must return RegentPolicyViolation.
        assert!(matches!(
            client.submit_regent_delegated_tx(
                seat1.address(),
                &regent,
                json!("not-an-object"),
                Some(50),
                None,
                false,
            ),
            Err(StewardError::RegentPolicyViolation(_))
        ));

        // Sequence-based multi-party batch (extra_signers = &[&seat1]) + retryable prelim + permanent prelim!
        let cred_cur = must(
            crate::amount::asset_currency_code(league_core::AssetId::Cred),
            "cred cur",
        );
        let mp_legs = vec![
            json!({
                "TransactionType": "TrustSet",
                "Account": seat1.address(),
                "LimitAmount": {
                    "currency": cred_cur,
                    "issuer": treasury.address(),
                    "value": "1000000"
                }
            }),
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "pay",
            ),
        ];
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("telINSUF_FEE_P".to_owned());
        let mp_res = must(
            client.submit_batch_all_or_nothing(
                &treasury,
                mp_legs.clone(),
                &[&seat1],
                None,
                None,
                None,
            ),
            "multi-party sequence batch after retryable prelim",
        );
        assert_eq!(mp_res.inners.len(), 2);

        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("temMALFORMED".to_owned());
        assert!(
            client
                .submit_batch_all_or_nothing(
                    &treasury,
                    mp_legs.clone(),
                    &[&seat1],
                    None,
                    None,
                    None
                )
                .is_err()
        );

        // Raw tx wave: permanent prelim error + validated tec* with require_tes_success false & true!
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("temMALFORMED".to_owned());
        assert!(
            client
                .submit_raw_tx_wave(vec![
                    WaveTxItem {
                        signer: &treasury,
                        tx_json: json!({
                            "TransactionType": "Payment",
                            "Account": treasury.address(),
                            "Destination": seat1.address(),
                            "Amount": "100"
                        }),
                        fee_floor_drops: None,
                        ticket_sequence: None,
                        require_tes_success: true,
                    },
                    WaveTxItem {
                        signer: &seat1,
                        tx_json: json!({
                            "TransactionType": "Payment",
                            "Account": seat1.address(),
                            "Destination": treasury.address(),
                            "Amount": "100"
                        }),
                        fee_floor_drops: None,
                        ticket_sequence: None,
                        require_tes_success: true,
                    },
                ])
                .is_err()
        );

        rpc.state.borrow_mut().force_outer_tec = Some("tecNO_ENTRY".to_owned());
        let allow_tec = must(
            client.submit_raw_tx_wave(vec![
                WaveTxItem {
                    signer: &treasury,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": treasury.address(),
                        "Destination": seat1.address(),
                        "Amount": "100"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: false,
                },
                WaveTxItem {
                    signer: &seat1,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": seat1.address(),
                        "Destination": treasury.address(),
                        "Amount": "100"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
            ]),
            "raw wave allow tec",
        );
        assert_eq!(allow_tec.len(), 2);

        rpc.state.borrow_mut().force_outer_tec = Some("tecUNFUNDED".to_owned());
        assert!(
            client
                .submit_raw_tx_wave(vec![
                    WaveTxItem {
                        signer: &treasury,
                        tx_json: json!({
                            "TransactionType": "Payment",
                            "Account": treasury.address(),
                            "Destination": seat1.address(),
                            "Amount": "100"
                        }),
                        fee_floor_drops: None,
                        ticket_sequence: None,
                        require_tes_success: true,
                    },
                    WaveTxItem {
                        signer: &seat1,
                        tx_json: json!({
                            "TransactionType": "Payment",
                            "Account": seat1.address(),
                            "Destination": treasury.address(),
                            "Amount": "100"
                        }),
                        fee_floor_drops: None,
                        ticket_sequence: None,
                        require_tes_success: true,
                    },
                ])
                .is_err()
        );

        // Batch wave: retryable prelim fallback + permanent prelim error + outer tec* error!
        let mut outer_tp = TicketPool::default();
        must(
            outer_tp.refresh_from_ledger(&client, treasury.address()),
            "tp",
        );
        let mut inner_tps = BTreeMap::new();
        let legs = vec![
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "l1",
            ),
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "l2",
            ),
        ];
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("telINSUF_FEE_P".to_owned());
        let bw_retry = must(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: legs.clone(),
                    extra_signers: Vec::new(),
                }],
                &mut outer_tp,
                &mut inner_tps,
            ),
            "batch wave retryable prelim",
        );
        assert_eq!(bw_retry.len(), 1);

        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("temMALFORMED".to_owned());
        assert!(
            client
                .submit_batch_wave(
                    vec![WaveBatchItem {
                        outer_signer: &treasury,
                        inner_templates: legs.clone(),
                        extra_signers: Vec::new(),
                    }],
                    &mut outer_tp,
                    &mut inner_tps,
                )
                .is_err()
        );

        rpc.state.borrow_mut().force_outer_tec = Some("tecINSUFFICIENT_RESERVE".to_owned());
        assert!(
            client
                .submit_batch_wave(
                    vec![WaveBatchItem {
                        outer_signer: &treasury,
                        inner_templates: legs,
                        extra_signers: Vec::new(),
                    }],
                    &mut outer_tp,
                    &mut inner_tps,
                )
                .is_err()
        );

        // Faucet parser + transport retry + exhaustion error paths!
        let prewarm_policy = TreasuryPrewarmPolicy {
            target_xrp_drops: 100 * DROPS_PER_XRP,
            max_faucet_calls: 2,
            max_retries_per_grant: 2,
            inter_call_delay: Duration::ZERO,
            fallback_rate_limit_backoff: Duration::ZERO,
            max_retry_after_secs: 1,
            account_wait_poll: Duration::ZERO,
            account_wait_max_polls: 1,
            ..TreasuryPrewarmPolicy::default()
        };
        let fast_submit = SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_attempts: 2,
            ..SubmitPolicy::default()
        };
        // Non-JSON 200
        let f_nonjson = ScriptedFaucet::new(
            rpc.clone(),
            vec![Ok(FaucetHttpResponse {
                status: 200,
                retry_after_secs: None,
                body_json: None,
                body_text: "not json".to_owned(),
            })],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &f_nonjson, fast_submit, None, &prewarm_policy)
                .is_err()
        );
        // Missing seed
        let f_noseed = ScriptedFaucet::new(
            rpc.clone(),
            vec![Ok(FaucetHttpResponse {
                status: 200,
                retry_after_secs: None,
                body_json: Some(json!({ "account": { "classicAddress": seat1.address() } })),
                body_text: "{}".to_owned(),
            })],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &f_noseed, fast_submit, None, &prewarm_policy)
                .is_err()
        );
        // Missing address
        let s_ok = fresh_ed25519_seed();
        let f_noaddr = ScriptedFaucet::new(
            rpc.clone(),
            vec![Ok(FaucetHttpResponse {
                status: 200,
                retry_after_secs: None,
                body_json: Some(json!({ "seed": s_ok, "account": {} })),
                body_text: "{}".to_owned(),
            })],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &f_noaddr, fast_submit, None, &prewarm_policy)
                .is_err()
        );
        // Seed vs address mismatch
        let f_mismatch = ScriptedFaucet::new(
            rpc.clone(),
            vec![Ok(FaucetHttpResponse {
                status: 200,
                retry_after_secs: None,
                body_json: Some(json!({
                    "seed": s_ok,
                    "account": { "classicAddress": seat1.address() }
                })),
                body_text: "{}".to_owned(),
            })],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &f_mismatch, fast_submit, None, &prewarm_policy)
                .is_err()
        );
        // Transport error retry -> exhaustion!
        let f_transport = ScriptedFaucet::new(
            rpc.clone(),
            vec![
                Err("connection reset".to_owned()),
                Err("connection reset".to_owned()),
                Err("connection reset".to_owned()),
            ],
        );
        assert!(
            prewarm_testnet_treasury(&testnet, &f_transport, fast_submit, None, &prewarm_policy)
                .is_err()
        );

        // Relative path normalization + wait_for_validated_account timeout + post-LLS wave re-check
        // + batch wave ticket exhaustion guards!
        let rel_ok = validate_treasury_file_outside_dirs(
            Path::new("nonexistent_rel_treasury_guard_check.json"),
            &[Path::new("__nonexistent_forbidden_root__")],
        );
        assert!(rel_ok.is_ok());

        let ghost_seed = fresh_ed25519_seed();
        let ghost_acc = must(StandAloneAccount::from_ed25519_seed(&ghost_seed), "ghost");
        assert!(
            wait_for_validated_account(&client, ghost_acc.address(), Duration::ZERO, 2).is_err()
        );

        // Trigger post-LLS re-check validation in both submit_raw_tx_wave & submit_batch_wave!
        rpc.state.borrow_mut().hide_tx_lookups_remaining = 12;
        let post_lls_raw = must(
            client.submit_raw_tx_wave(vec![
                WaveTxItem {
                    signer: &treasury,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": treasury.address(),
                        "Destination": seat1.address(),
                        "Amount": "101"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
                WaveTxItem {
                    signer: &seat1,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": seat1.address(),
                        "Destination": treasury.address(),
                        "Amount": "102"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: None,
                    require_tes_success: true,
                },
            ]),
            "raw wave post-LLS re-check",
        );
        assert_eq!(post_lls_raw.len(), 2);

        let legs_recheck = vec![
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "l1",
            ),
            must(
                payment_iou_json(
                    treasury.address(),
                    seat1.address(),
                    treasury.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "l2",
            ),
        ];
        rpc.state.borrow_mut().hide_tx_lookups_remaining = 6;
        let post_lls_batch = must(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: legs_recheck.clone(),
                    extra_signers: Vec::new(),
                }],
                &mut outer_tp,
                &mut inner_tps,
            ),
            "batch wave post-LLS re-check",
        );
        assert_eq!(post_lls_batch.len(), 1);

        // Batch wave TicketPoolExhausted on empty outer pool & missing inner seat pool!
        let mut empty_outer = TicketPool::default();
        assert!(matches!(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: legs_recheck,
                    extra_signers: Vec::new(),
                }],
                &mut empty_outer,
                &mut inner_tps,
            ),
            Err(StewardError::TicketPoolExhausted(_))
        ));
        let mut single_outer = TicketPool::default();
        single_outer.push_front(515);
        assert!(matches!(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &treasury,
                    inner_templates: mp_legs,
                    extra_signers: vec![&seat1],
                }],
                &mut single_outer,
                &mut inner_tps,
            ),
            Err(StewardError::TicketPoolExhausted(_))
        ));
    }

    #[test]
    fn expanded_validated_ledger_cache_verifies_batch_inners_and_chunking_caps_per_account() {
        // Multi-account wave chunking packs up to 24 across accounts while keeping every account <= 8.
        let mut mixed = vec!["rSteward"; 5];
        for _ in 0..4 {
            mixed.push("rSeat0");
            mixed.push("rSeat1");
        }
        assert_eq!(next_wave_chunk_end(&mixed, 0), 13);
        let single = vec!["rSteward"; 11];
        assert_eq!(next_wave_chunk_end(&single, 0), 8);
        assert_eq!(next_wave_chunk_end(&single, 8), 11);

        let outer_hash = "AA".repeat(32);
        let inner1 = "11".repeat(32);
        let inner2 = "22".repeat(32);
        let tx_rpc_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tx_rpc_bg = std::sync::Arc::clone(&tx_rpc_calls);
        let outer_c = outer_hash.clone();
        let i1_c = inner1.clone();
        let i2_c = inner2.clone();

        struct ExpandedMock {
            outer: String,
            i1: String,
            i2: String,
            tx_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl XrplRpcClient for ExpandedMock {
            fn network_id(&self) -> u32 {
                TESTNET_NETWORK_ID
            }
            fn is_standalone(&self) -> bool {
                false
            }
            fn rpc_call(&self, method: &str, params: Value) -> Result<Value, StewardError> {
                match method {
                    "ledger" if params.get("ledger_index") == Some(&json!(500)) => Ok(json!({
                        "validated": true,
                        "ledger": {
                            "transactions": [
                                {
                                    "hash": self.i1,
                                    "metaData": {
                                        "ParentBatchID": self.outer,
                                        "TransactionResult": "tesSUCCESS"
                                    }
                                },
                                {
                                    "hash": self.i2,
                                    "metaData": {
                                        "ParentBatchID": self.outer,
                                        "TransactionResult": "tesSUCCESS"
                                    }
                                }
                            ]
                        }
                    })),
                    "ledger" => Ok(json!({ "validated": false })),
                    "tx" => {
                        self.tx_calls
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err(StewardError::Protocol("unexpected tx rpc".into()))
                    }
                    _ => Ok(json!({})),
                }
            }
            fn lookup_tx(&self, _tx_hash: &str) -> Result<Value, StewardError> {
                self.tx_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(StewardError::Protocol("unexpected lookup_tx".into()))
            }
            fn advance_ledger_if_standalone(&self) -> Result<(), StewardError> {
                Ok(())
            }
            fn verify_boot_amendments(&self) -> Result<Vec<String>, StewardError> {
                Ok(Vec::new())
            }
        }

        let mock = ExpandedMock {
            outer: outer_c,
            i1: i1_c,
            i2: i2_c,
            tx_calls: tx_rpc_bg,
        };
        assert!(fetch_expanded_validated_ledger_txs(&mock, 0).is_empty());
        assert!(fetch_expanded_validated_ledger_txs(&mock, 499).is_empty());

        let mut cache = BTreeMap::new();
        let verified = must(
            verify_batch_inners_at_ledger(
                &mock,
                &outer_hash,
                500,
                &[inner1.clone(), inner2.clone()],
                &mut cache,
            ),
            "verify from expanded ledger cache",
        );
        assert_eq!(verified.len(), 2);
        assert_eq!(verified[0].ledger_index, 500);
        assert_eq!(verified[1].parent_batch_id, outer_hash);
        assert_eq!(
            tx_rpc_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "expanded ledger verification must avoid per-inner tx RPC calls"
        );
    }

    #[test]
    fn seat_outer_signed_batch_wave_pops_from_inner_pool_and_retries_cleanly() {
        let steward = must(StandAloneAccount::generate_ed25519(), "steward");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "seat0");
        let seat1 = must(StandAloneAccount::generate_ed25519(), "seat1");
        let rpc = MockTestnetRpc::new(steward.address(), 100 * DROPS_PER_XRP);
        rpc.set_account(
            seat0.address(),
            20 * DROPS_PER_XRP,
            1,
            vec![101, 102, 103, 104],
        );
        rpc.set_account(
            seat1.address(),
            20 * DROPS_PER_XRP,
            1,
            vec![201, 202, 203, 204],
        );
        // Force the 2nd batch in the wave to take a retryable preliminary error (`telINSUF_FEE_P`)
        // so `retry_restore` exercises seat-outer + steward-extra ticket pool swapping and restore!
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("tesSUCCESS".to_owned());
        rpc.state
            .borrow_mut()
            .submit_override
            .push_back("telINSUF_FEE_P".to_owned());

        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let client = TestnetLedgerClient::with_config(
            &testnet,
            must(steward.clone_ed25519(), "clone steward"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                max_attempts: 3,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig::default(),
        );

        let mut steward_pool = TicketPool::default();
        steward_pool.replace_tickets(vec![501, 502, 503]);
        let mut seat_pools = BTreeMap::new();
        let mut s0_pool = TicketPool::default();
        s0_pool.replace_tickets(vec![101, 102, 103]);
        let mut s1_pool = TicketPool::default();
        s1_pool.replace_tickets(vec![201, 202, 203]);
        seat_pools.insert(seat0.address().to_owned(), s0_pool);
        seat_pools.insert(seat1.address().to_owned(), s1_pool);

        let mk_pair = |seat: &StandAloneAccount, cur: &str| {
            vec![
                json!({
                    "TransactionType": "TrustSet",
                    "Account": seat.address(),
                    "LimitAmount": {
                        "currency": cur,
                        "issuer": steward.address(),
                        "value": "1000000"
                    }
                }),
                json!({
                    "TransactionType": "TrustSet",
                    "Account": steward.address(),
                    "LimitAmount": {
                        "currency": cur,
                        "issuer": seat.address(),
                        "value": "0"
                    }
                }),
            ]
        };

        let verified = must(
            client.submit_batch_wave(
                vec![
                    WaveBatchItem {
                        outer_signer: &seat0,
                        inner_templates: mk_pair(&seat0, "MKT"),
                        extra_signers: vec![&steward],
                    },
                    WaveBatchItem {
                        outer_signer: &seat1,
                        inner_templates: mk_pair(&seat1, "R00"),
                        extra_signers: vec![&steward],
                    },
                ],
                &mut steward_pool,
                &mut seat_pools,
            ),
            "seat-outer submit_batch_wave",
        );
        assert_eq!(verified.len(), 2);
        // Each seat consumed 1 outer + 1 inner ticket (leaving 1 of 3); steward consumed 2 inner tickets (leaving 1 of 3).
        assert_eq!(steward_pool.remaining(), 1);
        assert_eq!(seat_pools[seat0.address()].remaining(), 1);
        assert_eq!(seat_pools[seat1.address()].remaining(), 1);

        // Also cover StandAlone::submit_batch_wave seat-outer ticket popping.
        let sa_node = ScriptedXrplNode::new();
        let sa = must(
            StandAlone::with_transport("http://127.0.0.1:5005", sa_node),
            "sa",
        );
        let mut sa_steward_pool = TicketPool::default();
        sa_steward_pool.replace_tickets(vec![701]);
        let mut sa_seat_pools = BTreeMap::new();
        let mut sa_s0 = TicketPool::default();
        sa_s0.replace_tickets(vec![801]);
        sa_seat_pools.insert(seat0.address().to_owned(), sa_s0);
        let sa_res = must(
            sa.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &seat0,
                    inner_templates: mk_pair(&seat0, "MKT"),
                    extra_signers: vec![&steward],
                }],
                &mut sa_steward_pool,
                &mut sa_seat_pools,
            ),
            "sa seat-outer batch wave",
        );
        assert_eq!(sa_res.len(), 1);
        assert_eq!(sa_seat_pools[seat0.address()].remaining(), 0);
        assert_eq!(sa_steward_pool.remaining(), 1);
    }

    #[test]
    fn wave_poll_timeout_preserves_candidate_hashes_and_tickets_until_late_validation() {
        let steward = must(StandAloneAccount::generate_ed25519(), "steward");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "seat0");
        let rpc = MockTestnetRpc::new(steward.address(), 100 * DROPS_PER_XRP);
        rpc.set_account(seat0.address(), 20 * DROPS_PER_XRP, 1, vec![101, 102, 103]);
        rpc.set_account(
            steward.address(),
            100 * DROPS_PER_XRP,
            10,
            vec![501, 502, 503, 504],
        );

        let testnet = must(
            Testnet::with_transport(rpc.clone(), "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let client = TestnetLedgerClient::with_config(
            &testnet,
            must(steward.clone_ed25519(), "clone"),
            SubmitPolicy {
                lls_offset: 8,
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 1,
                max_attempts: 2,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig::default(),
        );

        // 1. Raw tx wave with `ticket_sequence = Some(...)` times out after 1 poll (while
        // val_seq <= lls) because tx lookup is delayed (`hide_tx_lookups_remaining = 3`).
        // Fallback must keep the original candidate hash and poll until it validates cleanly
        // WITHOUT submitting duplicate txs or pulling fresh pool tickets!
        rpc.state.borrow_mut().hide_tx_lookups_remaining = 3;
        let raw_replies = must(
            client.submit_raw_tx_wave(vec![
                WaveTxItem {
                    signer: &steward,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": steward.address(),
                        "Destination": seat0.address(),
                        "Amount": "100"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: Some(501),
                    require_tes_success: true,
                },
                WaveTxItem {
                    signer: &seat0,
                    tx_json: json!({
                        "TransactionType": "Payment",
                        "Account": seat0.address(),
                        "Destination": steward.address(),
                        "Amount": "100"
                    }),
                    fee_floor_drops: None,
                    ticket_sequence: Some(101),
                    require_tes_success: true,
                },
            ]),
            "raw wave timeout preserves candidate hashes",
        );
        assert_eq!(raw_replies.len(), 2);
        assert_eq!(
            rpc.state.borrow().submitted_decoded.len(),
            2,
            "fallback must recover the original wave submissions without re-submitting"
        );

        // 2. Batch wave times out after 1 poll while `val_seq <= lls` (`hide_tx_lookups_remaining = 2`).
        // Fallback `submit_batch_reliable_seeded` must resolve the original `outer_hash` without
        // re-submitting a second Batch or burning extra spare tickets!
        let cred_cur = must(
            crate::amount::asset_currency_code(league_core::AssetId::Cred),
            "cred",
        );
        let batch_legs = vec![
            json!({
                "TransactionType": "TrustSet",
                "Account": seat0.address(),
                "LimitAmount": {
                    "currency": cred_cur,
                    "issuer": steward.address(),
                    "value": "1000000"
                }
            }),
            must(
                payment_iou_json(
                    steward.address(),
                    seat0.address(),
                    steward.address(),
                    &cred_cur,
                    UNIT_SCALE,
                ),
                "leg",
            ),
        ];
        let mut outer_pool = TicketPool::default();
        outer_pool.replace_tickets(vec![502, 503, 504]);
        let mut inner_pools = BTreeMap::new();
        let mut seat_pool = TicketPool::default();
        seat_pool.replace_tickets(vec![102, 103]);
        inner_pools.insert(seat0.address().to_owned(), seat_pool);

        rpc.state.borrow_mut().submitted_decoded.clear();
        rpc.state.borrow_mut().hide_tx_lookups_remaining = 2;
        let batch_res = must(
            client.submit_batch_wave(
                vec![WaveBatchItem {
                    outer_signer: &steward,
                    inner_templates: batch_legs,
                    extra_signers: vec![&seat0],
                }],
                &mut outer_pool,
                &mut inner_pools,
            ),
            "batch wave timeout preserves candidate batch hash",
        );
        assert_eq!(batch_res.len(), 1);
        assert_eq!(
            rpc.state.borrow().submitted_decoded.len(),
            1,
            "seeded batch fallback must validate original Batch without double-submission"
        );
        // Only 1 outer (502) + 1 inner (503) popped for steward and 1 inner (102) for seat0.
        assert_eq!(outer_pool.remaining(), 1);
        assert_eq!(inner_pools[seat0.address()].remaining(), 1);
    }

    #[test]
    fn raw_tx_wave_progress_retains_sibling_completions_when_another_item_fails() {
        let steward = must(StandAloneAccount::generate_ed25519(), "steward");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "seat0");
        let seat1 = must(StandAloneAccount::generate_ed25519(), "seat1");
        let rpc = MockTestnetRpc::new(steward.address(), 100 * DROPS_PER_XRP);
        rpc.set_account(seat0.address(), 20 * DROPS_PER_XRP, 1, vec![101]);
        rpc.set_account(seat1.address(), 20 * DROPS_PER_XRP, 1, vec![102]);
        let tn = must(
            Testnet::with_transport(rpc.clone(), "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let client = TestnetLedgerClient::with_config(
            &tn,
            must(steward.clone_ed25519(), "clone steward"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 1,
                max_attempts: 1,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 2,
                ..TestnetFundingConfig::default()
            },
        );

        let outcomes = client.submit_raw_tx_wave_progress(vec![
            WaveTxItem {
                signer: &seat0,
                tx_json: json!({
                    "TransactionType": "Payment",
                    "Account": seat0.address(),
                    "Destination": steward.address(),
                    "Amount": "100"
                }),
                fee_floor_drops: None,
                ticket_sequence: Some(101),
                require_tes_success: true,
            },
            WaveTxItem {
                signer: &seat1,
                tx_json: json!({
                    "TransactionType": "Payment",
                    "Destination": steward.address(),
                    "Amount": "100"
                }),
                fee_floor_drops: None,
                ticket_sequence: Some(102),
                require_tes_success: true,
            },
        ]);
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes[0].is_ok(),
            "first sibling tx completion must be retained even when sibling lacks Account"
        );
        assert!(matches!(outcomes[1], Err(StewardError::Protocol(_))));
    }
}
