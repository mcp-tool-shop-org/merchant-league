//! Structured error types for `league-steward` (`SHIP_GATE.md` `:26`, `scrub_secret_text`).

use std::fmt;

use league_core::{EngineError, Units};
use league_error::{StructuredError, ToStructuredError, scrub_secret_text};
use league_ledger::client::LedgerError;
use league_standalone::client::StandAloneError;

use crate::firewall::IngressDropRecord;

/// Errors returned by [`crate::GameTableSteward`], codec builders, and ingress firewall checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StewardError {
    /// Underlying stand-alone `xrpld` harness or RPC error.
    StandAlone(StandAloneError),
    /// Underlying public XRPL Testnet client or failover RPC error.
    Ledger(LedgerError),
    /// Pure-state `TurnEngine` or replay verification error.
    Engine(EngineError),
    /// Ledger index fell backwards beyond [`league_season::LEDGER_LAG_TOLERANCE`].
    LedgerRewind {
        /// Highest validated ledger index previously seen.
        previous_ledger: u64,
        /// Newly observed validated ledger index.
        observed_ledger: u64,
    },
    /// Authority genesis flags or `TransferRate` failed verification on `xrpld`.
    GenesisFlagsMismatch(String),
    /// Pre-allocated `TicketCreate` pool is exhausted or could not be replenished.
    TicketPoolExhausted(String),
    /// `CancelOffer` refused because validated ledger `close_time` reached `cancel_lock`.
    CancelLocked {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Current table Unix timestamp derived from validated `close_time`.
        close_unix: u64,
        /// Configured cancel-lock cutoff timestamp for `turn`.
        lock_unix: u64,
    },
    /// Commit rejected because validated ledger `close_time` exceeded `commit_close_unix`.
    CommitWindowClosed {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Validated commit transaction ledger timestamp.
        close_unix: u64,
        /// Configured commit cutoff timestamp for `turn`.
        deadline_unix: u64,
    },
    /// Scheduled `drand` round was not strictly after `commit_close_unix` (`#51`).
    BeaconNotPostCommit {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Scheduled `drand` quicknet round.
        round: u64,
        /// Round publication Unix timestamp `t_round(round)`.
        round_unix: u64,
        /// Commit cutoff Unix timestamp `T_commit_close(turn)`.
        deadline_unix: u64,
    },
    /// Transaction dropped by the `MemoData` ingress firewall (never retains raw payload bytes).
    FirewallDropped(IngressDropRecord),
    /// Outer `Batch` (`XLS-56`) succeeded or rolled back while an inner transaction failed validation.
    BatchInnerFailed {
        /// Outer `Batch` transaction hash.
        outer_hash: String,
        /// Pre-computed inner transaction hash that failed or lacked `ParentBatchID`.
        inner_hash: String,
        /// Machine-readable reason without secret/memo material.
        detail: String,
    },
    /// Seat trust-line balance on `xrpld` is smaller than the planned `Clawback` debit.
    InsufficientLineForClawback {
        /// Seat index (`0..seat_count`).
        seat: u8,
        /// XRPL currency code.
        currency: String,
        /// Observed live balance in milli-units.
        have_milli: Units,
        /// Required clawback amount in milli-units.
        need_milli: Units,
    },
    /// Live `xrpld` `account_lines` or scoreboard diverged from `TurnEngine` integer milli-units.
    BalanceDivergence {
        /// Seat or Steward description.
        target: String,
        /// XRPL currency code or metric label.
        currency: String,
        /// Expected integer milli-unit balance from `TurnEngine`.
        expected_milli: Units,
        /// Observed integer milli-unit balance from `xrpld`.
        observed_milli: Units,
    },
    /// Event-sourced Archivist mirror integrity, replay digest, or deserialization error.
    ArchivistIntegrity(String),
    /// 3-wave Phoenix state rehydration failed or exceeded the 3-ledger-close budget.
    PhoenixRehydrationFailed(String),
    /// RPC node's `complete_ledgers` has a gap covering `[start_ledger..=end_ledger]`,
    /// blocking safe `tefMAX_LEDGER` expiry determination.
    HistoryGap {
        /// First ledger index `A` where the transaction could have landed.
        start_ledger: u64,
        /// `LastLedgerSequence` upper bound.
        end_ledger: u64,
        /// Raw `complete_ledgers` range string reported by the RPC node.
        complete_ledgers: String,
    },
    /// Standing Regent delegated transaction violated safety policy (e.g. embedded in `Batch`,
    /// unpermitted transaction type, or XRP burn/self-payment).
    RegentPolicyViolation(String),
    /// Multi-relay `drand quicknet` fetch or BLS12-381 verification failed across all configured relays.
    DrandRelayFailed(String),
    /// Consensus-anchored XRPL header resolution (`[L_last ..= L_anchor]`) failed or found an invalid chain.
    DrandAnchorFailed(String),
    /// Durable SQLite WAL store open, pragma, schema, transaction, or secret-guard error.
    Storage(String),
    /// Protocol or encoding invariant failure.
    Protocol(String),
    /// Contextual CLI, healthcheck, storage, or startup-reconciliation error preserving stable
    /// machine error codes while providing domain-accurate summaries, remediation hints, and retryability.
    Contextual {
        /// Stable `SCREAMING_SNAKE_CASE` error identifier (`"STEWARD_PROTOCOL"`, `"STEWARD_STORAGE"`, etc.).
        code: &'static str,
        /// Concise high-level summary phrase without repeating `detail`.
        summary: String,
        /// Specific scrubbed detail displayed after `summary` and stored in `StructuredError.cause`.
        detail: String,
        /// Actionable operator remediation hint tailored to this failure domain.
        hint: &'static str,
        /// Whether retrying the identical operation may succeed automatically.
        retryable: bool,
    },
}

impl From<StandAloneError> for StewardError {
    fn from(value: StandAloneError) -> Self {
        Self::StandAlone(value)
    }
}

impl From<LedgerError> for StewardError {
    fn from(value: LedgerError) -> Self {
        Self::Ledger(value)
    }
}

impl From<EngineError> for StewardError {
    fn from(value: EngineError) -> Self {
        Self::Engine(value)
    }
}

impl fmt::Display for StewardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StandAlone(err) => write!(f, "{err}"),
            Self::Ledger(err) => write!(f, "{err}"),
            Self::Engine(err) => write!(f, "{err}"),
            Self::LedgerRewind {
                previous_ledger,
                observed_ledger,
            } => write!(
                f,
                "validated ledger went backwards from {previous_ledger} to {observed_ledger}"
            ),
            Self::GenesisFlagsMismatch(msg) => {
                write!(f, "authority genesis flags mismatch: {msg}")
            }
            Self::TicketPoolExhausted(msg) => write!(f, "ticket pool error: {msg}"),
            Self::CancelLocked {
                turn,
                close_unix,
                lock_unix,
            } => write!(
                f,
                "turn {turn} cancel lock active at validated close_time {close_unix} (cutoff {lock_unix})"
            ),
            Self::CommitWindowClosed {
                turn,
                close_unix,
                deadline_unix,
            } => write!(
                f,
                "turn {turn} commit window closed at {close_unix} (deadline {deadline_unix})"
            ),
            Self::BeaconNotPostCommit {
                turn,
                round,
                round_unix,
                deadline_unix,
            } => write!(
                f,
                "turn {turn} drand round {round} ({round_unix}) is not strictly after commit deadline {deadline_unix}"
            ),
            Self::FirewallDropped(rec) => write!(
                f,
                "memo firewall dropped tx {} from {} ({})",
                rec.tx_hash, rec.sender, rec.reason
            ),
            Self::BatchInnerFailed {
                outer_hash,
                inner_hash,
                detail,
            } => write!(
                f,
                "batch {outer_hash} inner tx {inner_hash} verification failed: {detail}"
            ),
            Self::InsufficientLineForClawback {
                seat,
                currency,
                have_milli,
                need_milli,
            } => write!(
                f,
                "seat {seat} trust line {currency} holds {have_milli} milli-units, below clawback {need_milli}"
            ),
            Self::BalanceDivergence {
                target,
                currency,
                expected_milli,
                observed_milli,
            } => write!(
                f,
                "balance divergence on {target} {currency}: expected {expected_milli} milli, observed {observed_milli} milli"
            ),
            Self::ArchivistIntegrity(msg) => write!(f, "archivist mirror error: {msg}"),
            Self::PhoenixRehydrationFailed(msg) => {
                write!(f, "phoenix state rehydration failed: {msg}")
            }
            Self::HistoryGap {
                start_ledger,
                end_ledger,
                complete_ledgers,
            } => write!(
                f,
                "complete_ledgers {complete_ledgers:?} does not cover [{start_ledger}..={end_ledger}]; refusing to declare expiry"
            ),
            Self::RegentPolicyViolation(msg) => {
                write!(f, "regent delegated transaction refused: {msg}")
            }
            Self::DrandRelayFailed(msg) => {
                write!(f, "drand quicknet multi-relay fetch failed: {msg}")
            }
            Self::DrandAnchorFailed(msg) => {
                write!(
                    f,
                    "drand L_anchor consensus header resolution failed: {msg}"
                )
            }
            Self::Storage(msg) => write!(f, "durable steward storage error: {msg}"),
            Self::Protocol(msg) => write!(f, "steward protocol error: {msg}"),
            Self::Contextual {
                summary, detail, ..
            } => {
                if detail.is_empty() {
                    write!(f, "{summary}")
                } else {
                    write!(f, "{summary}: {detail}")
                }
            }
        }
    }
}

impl std::error::Error for StewardError {}

impl StewardError {
    /// Constructs a CLI/config/guard error preserving `"STEWARD_PROTOCOL"` with CLI usage hint.
    #[must_use]
    pub(crate) fn cli_usage(detail: impl Into<String>) -> Self {
        Self::Contextual {
            code: "STEWARD_PROTOCOL",
            summary: "invalid CLI argument or configuration".to_owned(),
            detail: detail.into(),
            hint: "verify subcommand flags, STEWARD_* environment variables, and fail-closed guards",
            retryable: false,
        }
    }

    /// Constructs a retryable loopback healthcheck failure preserving `"STEWARD_PROTOCOL"`.
    #[must_use]
    pub(crate) fn healthcheck_failed(attempts: u32, detail: impl Into<String>) -> Self {
        Self::Contextual {
            code: "STEWARD_PROTOCOL",
            summary: format!("healthcheck failed after {attempts} attempt(s)"),
            detail: detail.into(),
            hint: "verify 'league-steward serve' is running on the configured loopback host/port and inspect GET /v1/healthz for degraded status",
            retryable: true,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn reconciliation_halt(summary: &'static str, detail: impl Into<String>) -> Self {
        Self::reconciliation_halt_with_hint(
            summary,
            detail,
            "run 'league-steward reconcile --data-dir <path>' and 'league-steward status --data-dir <path>' to inspect interrupted tx_intents and determine whether '--apply' or manual WAL recovery is required before restarting serve",
        )
    }

    /// Constructs a startup reconciliation halt error with an outcome-specific remediation hint.
    #[must_use]
    pub(crate) fn reconciliation_halt_with_hint(
        summary: &'static str,
        detail: impl Into<String>,
        hint: &'static str,
    ) -> Self {
        Self::Contextual {
            code: "STEWARD_PROTOCOL",
            summary: summary.to_owned(),
            detail: detail.into(),
            hint,
            retryable: false,
        }
    }

    /// Wraps a transient poll-loop error after exhausting `TransientPollRetryPolicy`, preserving
    /// the inner `code()` and `is_transient()` while reporting `attempt/max_attempts` and
    /// operator diagnostic commands (`status` / `preflight` / `reconcile`).
    #[must_use]
    pub(crate) fn exhausted_poll_retry(inner: &Self, attempt: u32, max_attempts: u32) -> Self {
        Self::Contextual {
            code: inner.code(),
            summary: format!(
                "transient poll retry budget exhausted ({attempt}/{max_attempts} attempts)"
            ),
            detail: scrub_secret_text(&inner.to_string()),
            hint: "run 'league-steward status --data-dir <path>', 'league-steward preflight', or 'league-steward reconcile --data-dir <path>' to inspect persisted state and Testnet/drand reachability before restarting serve",
            retryable: inner.is_transient(),
        }
    }

    /// Constructs a durable storage error with a domain-specific recovery hint (`"STEWARD_STORAGE"`).
    #[must_use]
    pub(crate) fn storage_with_hint(
        summary: &'static str,
        detail: impl Into<String>,
        hint: &'static str,
    ) -> Self {
        Self::Contextual {
            code: "STEWARD_STORAGE",
            summary: summary.to_owned(),
            detail: detail.into(),
            hint,
            retryable: false,
        }
    }

    /// Returns `true` when this error reflects a transient RPC, relay, clock, or HTTP condition
    /// that may resolve on automatic retry (`daemon` poll loop & HTTP `503 Retry-After: 1`).
    #[must_use]
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Self::Ledger(LedgerError::Transport(_) | LedgerError::Reply(_))
            | Self::StandAlone(StandAloneError::Transport(_) | StandAloneError::Reply(_))
            | Self::DrandRelayFailed(_)
            | Self::DrandAnchorFailed(_)
            | Self::HistoryGap { .. } => true,
            Self::Ledger(LedgerError::Rpc { error, .. })
            | Self::StandAlone(StandAloneError::Rpc { error, .. }) => !matches!(
                error.as_str(),
                "actNotFound" | "invalidParams" | "unknownCmd"
            ),
            Self::StandAlone(StandAloneError::TxFailed { result, .. }) => {
                result.starts_with("tel")
                    || result.starts_with("ter")
                    || matches!(result.as_str(), "tefMAX_LEDGER" | "max_attempts_exhausted")
            }
            Self::Protocol(msg) => {
                msg.contains("did not reach")
                    || msg.contains("future round")
                    || msg.contains("HTTP timeout")
                    || msg.contains("rate limit")
                    || msg.contains("temporarily unavailable")
                    || msg.contains("timed out")
            }
            Self::Contextual { retryable, .. } => *retryable,
            _ => false,
        }
    }

    /// Stable `SCREAMING_SNAKE_CASE` error identifier (`SHIP_GATE.md` `:26`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::StandAlone(err) => err.code(),
            Self::Ledger(err) => err.code(),
            Self::Engine(err) => err.code(),
            Self::LedgerRewind { .. } => "STEWARD_LEDGER_REWIND",
            Self::GenesisFlagsMismatch(_) => "STEWARD_GENESIS_FLAGS",
            Self::TicketPoolExhausted(_) => "STEWARD_TICKET_POOL",
            Self::CancelLocked { .. } => "STEWARD_CANCEL_LOCKED",
            Self::CommitWindowClosed { .. } => "STEWARD_COMMIT_CLOSED",
            Self::BeaconNotPostCommit { .. } => "STEWARD_BEACON_PRE_COMMIT",
            Self::FirewallDropped(_) => "STEWARD_MEMO_DROPPED",
            Self::BatchInnerFailed { .. } => "STEWARD_BATCH_INNER_FAILED",
            Self::InsufficientLineForClawback { .. } => "STEWARD_CLAWBACK_SHORTFALL",
            Self::BalanceDivergence { .. } => "STEWARD_BALANCE_DIVERGENCE",
            Self::ArchivistIntegrity(_) => "STEWARD_ARCHIVIST_INTEGRITY",
            Self::PhoenixRehydrationFailed(_) => "STEWARD_PHOENIX_FAILED",
            Self::HistoryGap { .. } => "STEWARD_HISTORY_GAP",
            Self::RegentPolicyViolation(_) => "STEWARD_REGENT_POLICY",
            Self::DrandRelayFailed(_) => "STEWARD_DRAND_RELAY",
            Self::DrandAnchorFailed(_) => "STEWARD_DRAND_ANCHOR",
            Self::Storage(_) => "STEWARD_STORAGE",
            Self::Protocol(_) => "STEWARD_PROTOCOL",
            Self::Contextual { code, .. } => code,
        }
    }
}

impl ToStructuredError for StewardError {
    fn to_structured_error(&self) -> StructuredError {
        match self {
            Self::StandAlone(err) => err.to_structured_error(),
            Self::Ledger(err) => err.to_structured_error(),
            Self::Engine(err) => err.to_structured_error(),
            Self::LedgerRewind { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "halt turn execution and trigger Phoenix state rehydration against the fresh ledger",
                false,
            ),
            Self::GenesisFlagsMismatch(detail) => StructuredError::new(
                self.code(),
                "authority genesis flags mismatch",
                "enable RequireAuth, Clawback, Locking, DefaultRipple, and DisallowXRP on Authority with TransferRate unset before issuing trust lines",
                false,
            )
            .with_cause(detail),
            Self::TicketPoolExhausted(detail) => StructuredError::new(
                self.code(),
                "ticket pool error",
                "allocate fresh tickets with TicketCreate before submitting concurrent turn transactions",
                true,
            )
            .with_cause(detail),
            Self::CancelLocked { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "cancel open offers before validated close_time reaches the turn cancel-lock cutoff",
                false,
            ),
            Self::CommitWindowClosed { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "submit Phase-2 commitments in a validated ledger at or before commit_close_unix",
                false,
            ),
            Self::BeaconNotPostCommit { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "schedule DrandSchedule so t_round(drand_round) is strictly greater than commit_close_unix",
                false,
            ),
            Self::FirewallDropped(rec) => StructuredError::new(
                self.code(),
                scrub_secret_text(&format!(
                    "memo firewall dropped tx {} from {}",
                    rec.tx_hash, rec.sender
                )),
                "send Phase-2 commits solely from seated accounts using MemoType ml.commit.v2 and 64-hex SHA-256 MemoData",
                false,
            )
            .with_cause(rec.reason.code()),
            Self::BatchInnerFailed {
                outer_hash,
                inner_hash,
                detail,
            } => StructuredError::new(
                self.code(),
                scrub_secret_text(&format!(
                    "batch {outer_hash} inner tx {inner_hash} verification failed"
                )),
                "inspect every inner Batch transaction result and ParentBatchID; aborted tfAllOrNothing batches leave balances untouched",
                false,
            )
            .with_cause(detail),
            Self::InsufficientLineForClawback { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "read live account_lines balances before constructing Clawback settlement legs",
                false,
            ),
            Self::BalanceDivergence { .. } => StructuredError::new(
                self.code(),
                scrub_secret_text(&self.to_string()),
                "reconcile account_lines against TurnEngine integer milli-units before advancing the turn",
                false,
            ),
            Self::ArchivistIntegrity(msg) => StructuredError::new(
                self.code(),
                "archivist mirror error",
                archivist_integrity_hint(msg),
                false,
            )
            .with_cause(msg),
            Self::PhoenixRehydrationFailed(msg) => StructuredError::new(
                self.code(),
                "phoenix state rehydration failed",
                "inspect the 3-wave Phoenix rehydration batches, tickets, and 3-ledger close budget",
                false,
            )
            .with_cause(msg),
            Self::HistoryGap {
                start_ledger,
                end_ledger,
                complete_ledgers,
            } => StructuredError::new(
                self.code(),
                format!(
                    "ledger history does not cover [{start_ledger}..={end_ledger}]; refusing to declare expiry"
                ),
                "fail over to an archival Testnet Clio RPC node covering the full [A..=LLS] window before retrying",
                true,
            )
            .with_cause(complete_ledgers),
            Self::RegentPolicyViolation(msg) => StructuredError::new(
                self.code(),
                "regent delegated transaction refused",
                "submit Standing Regent delegated actions standalone using only permitted non-burn game transaction types",
                false,
            )
            .with_cause(msg),
            Self::DrandRelayFailed(msg) => StructuredError::new(
                self.code(),
                "drand quicknet multi-relay fetch failed",
                "verify League of Entropy quicknet relays (api*.drand.sh v2 / drand.cloudflare.com v1) are reachable and retry once the target round has published",
                true,
            )
            .with_cause(msg),
            Self::DrandAnchorFailed(msg) => StructuredError::new(
                self.code(),
                "drand L_anchor consensus header resolution failed",
                "ensure validated XRPL headers cover L_last through the first consensus-time L_anchor (close_flags & 0x01 == 0) with valid parent_hash continuity",
                true,
            )
            .with_cause(msg),
            Self::Storage(msg) => {
                let (summary, hint) = storage_summary_and_hint(msg);
                StructuredError::new(self.code(), summary, hint, false).with_cause(msg)
            }
            Self::Protocol(msg) => StructuredError::new(
                self.code(),
                "steward protocol error",
                "check Steward protocol invariants and transaction encoding parameters",
                false,
            )
            .with_cause(msg),
            Self::Contextual {
                summary,
                detail,
                hint,
                retryable,
                ..
            } => {
                let err = StructuredError::new(
                    self.code(),
                    scrub_secret_text(summary),
                    hint,
                    *retryable,
                );
                if detail.is_empty() {
                    err
                } else {
                    err.with_cause(detail)
                }
            }
        }
    }
}

fn archivist_integrity_hint(msg: &str) -> &'static str {
    if msg.contains("unsupported archivist format_version 0 ")
        || msg.contains("unsupported archivist format_version 0(")
    {
        "inspect archivist.json for corruption or restore from a valid backup or SQLite ArchivistSnapshot in --data-dir"
    } else if msg.contains("unsupported archivist format_version ") {
        "upgrade league-steward to a release supporting this archivist.json format_version, or verify --data-dir"
    } else {
        "verify the event-sourced Archivist mirror hash chain and post-sweep state digests"
    }
}

fn storage_summary_and_hint(msg: &str) -> (&'static str, &'static str) {
    if msg.contains("steward store schema version ") && msg.contains("exceeds supported version") {
        (
            "unsupported SQLite store user_version",
            "upgrade league-steward to a release supporting this SQLite user_version, or verify --data-dir points to a compatible table store",
        )
    } else if msg.contains("invalid negative steward store schema version") {
        (
            "corrupt SQLite store user_version",
            "inspect or restore steward.sqlite3 from a valid SQLite WAL backup and verify --data-dir",
        )
    } else {
        (
            "durable steward storage error",
            "verify durable SQLite WAL path permissions, schema version, and ensure no secret seeds are written to SQLite",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::IngressDropReason;

    #[test]
    fn steward_error_codes_structured_shape_and_secret_scrubbing() {
        let ed_seed = "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r";
        let secp_seed = "sp5fghtJtpUorTwvof1NpDXAzNwf5";
        let drop_rec = IngressDropRecord {
            tx_hash: "ABCD".into(),
            sender: "rOutsider".into(),
            reason: IngressDropReason::UnseatedSender,
        };
        let cases = [
            (
                StewardError::StandAlone(StandAloneError::Transport(format!("Bearer {ed_seed}"))),
                "STANDALONE_TRANSPORT",
                true,
            ),
            (
                StewardError::from(LedgerError::Transport(format!("Bearer {ed_seed}"))),
                "LEDGER_TRANSPORT",
                true,
            ),
            (
                StewardError::Engine(EngineError::CancelLocked),
                "CANCEL_LOCKED",
                false,
            ),
            (
                StewardError::LedgerRewind {
                    previous_ledger: 2000,
                    observed_ledger: 5,
                },
                "STEWARD_LEDGER_REWIND",
                false,
            ),
            (
                StewardError::GenesisFlagsMismatch(format!("bad {ed_seed}")),
                "STEWARD_GENESIS_FLAGS",
                false,
            ),
            (
                StewardError::TicketPoolExhausted("empty".into()),
                "STEWARD_TICKET_POOL",
                true,
            ),
            (
                StewardError::CancelLocked {
                    turn: 3,
                    close_unix: 100,
                    lock_unix: 90,
                },
                "STEWARD_CANCEL_LOCKED",
                false,
            ),
            (
                StewardError::CommitWindowClosed {
                    turn: 3,
                    close_unix: 105,
                    deadline_unix: 100,
                },
                "STEWARD_COMMIT_CLOSED",
                false,
            ),
            (
                StewardError::BeaconNotPostCommit {
                    turn: 3,
                    round: 10,
                    round_unix: 100,
                    deadline_unix: 100,
                },
                "STEWARD_BEACON_PRE_COMMIT",
                false,
            ),
            (
                StewardError::FirewallDropped(drop_rec),
                "STEWARD_MEMO_DROPPED",
                false,
            ),
            (
                StewardError::BatchInnerFailed {
                    outer_hash: "OUT".into(),
                    inner_hash: "IN".into(),
                    detail: format!("tecFAIL {secp_seed}"),
                },
                "STEWARD_BATCH_INNER_FAILED",
                false,
            ),
            (
                StewardError::InsufficientLineForClawback {
                    seat: 1,
                    currency: "R00".into(),
                    have_milli: 500,
                    need_milli: 1_000,
                },
                "STEWARD_CLAWBACK_SHORTFALL",
                false,
            ),
            (
                StewardError::BalanceDivergence {
                    target: "seat 0".into(),
                    currency: "CRED".into(),
                    expected_milli: 1_000,
                    observed_milli: 999,
                },
                "STEWARD_BALANCE_DIVERGENCE",
                false,
            ),
            (
                StewardError::ArchivistIntegrity(format!("tampered {ed_seed}")),
                "STEWARD_ARCHIVIST_INTEGRITY",
                false,
            ),
            (
                StewardError::PhoenixRehydrationFailed(format!("budget exceeded {secp_seed}")),
                "STEWARD_PHOENIX_FAILED",
                false,
            ),
            (
                StewardError::HistoryGap {
                    start_ledger: 16_100,
                    end_ledger: 16_120,
                    complete_ledgers: "16111-98793".into(),
                },
                "STEWARD_HISTORY_GAP",
                true,
            ),
            (
                StewardError::RegentPolicyViolation(format!("batch delegate {ed_seed}")),
                "STEWARD_REGENT_POLICY",
                false,
            ),
            (
                StewardError::DrandRelayFailed(format!("all relays failed {ed_seed}")),
                "STEWARD_DRAND_RELAY",
                true,
            ),
            (
                StewardError::DrandAnchorFailed(format!("anchor gap {secp_seed}")),
                "STEWARD_DRAND_ANCHOR",
                true,
            ),
            (
                StewardError::Storage(format!("sqlite wal failure {ed_seed}")),
                "STEWARD_STORAGE",
                false,
            ),
            (
                StewardError::Protocol(format!("OPENROUTER_API_KEY=sk-or-secret999 {ed_seed}")),
                "STEWARD_PROTOCOL",
                false,
            ),
        ];

        for (err, expected_code, expect_retryable) in cases {
            assert_eq!(err.code(), expected_code);
            let se = err.to_structured_error();
            assert_eq!(se.code, expected_code);
            assert!(!se.hint.is_empty());
            assert_eq!(se.retryable, expect_retryable);
            let json = se
                .to_json_string()
                .unwrap_or_else(|e| panic!("json serialize: {e}"));
            let text = se.format_text();
            for rendered in [&json, &text, &se.message] {
                assert!(!rendered.contains(ed_seed), "leaked ed seed: {rendered}");
                assert!(
                    !rendered.contains(secp_seed),
                    "leaked secp seed: {rendered}"
                );
                assert!(
                    !rendered.contains("sk-or-secret999"),
                    "leaked api key: {rendered}"
                );
            }
        }
    }

    #[test]
    fn steward_error_no_duplicate_cause_and_contextual_operator_hints() {
        let drop_rec = IngressDropRecord {
            tx_hash: "DEAD".into(),
            sender: "rSeat0".into(),
            reason: IngressDropReason::InvalidDigestGrammar,
        };
        let no_dup_cases = [
            (
                StewardError::GenesisFlagsMismatch("lsfAllowTrustLineClawback missing".into()),
                "lsfAllowTrustLineClawback missing",
            ),
            (
                StewardError::TicketPoolExhausted("zero remaining tickets".into()),
                "zero remaining tickets",
            ),
            (
                StewardError::FirewallDropped(drop_rec),
                "INGRESS_INVALID_DIGEST",
            ),
            (
                StewardError::BatchInnerFailed {
                    outer_hash: "OUT9".into(),
                    inner_hash: "IN9".into(),
                    detail: "tecUNFUNDED_PAYMENT".into(),
                },
                "tecUNFUNDED_PAYMENT",
            ),
            (
                StewardError::ArchivistIntegrity("hash chain break at seq 4".into()),
                "hash chain break at seq 4",
            ),
            (
                StewardError::PhoenixRehydrationFailed("wave2 exceeded 3 ledgers".into()),
                "wave2 exceeded 3 ledgers",
            ),
            (
                StewardError::HistoryGap {
                    start_ledger: 100,
                    end_ledger: 120,
                    complete_ledgers: "105-120".into(),
                },
                "105-120",
            ),
            (
                StewardError::RegentPolicyViolation("forbidden OfferCancel".into()),
                "forbidden OfferCancel",
            ),
            (
                StewardError::DrandRelayFailed("all 3 relays returned HTTP 503".into()),
                "all 3 relays returned HTTP 503",
            ),
            (
                StewardError::DrandAnchorFailed("non-consensus anchor ledger".into()),
                "non-consensus anchor ledger",
            ),
            (
                StewardError::Storage("busy lock timeout".into()),
                "busy lock timeout",
            ),
            (
                StewardError::Protocol("malformed hex blob".into()),
                "malformed hex blob",
            ),
        ];
        for (err, sentinel) in no_dup_cases {
            let se = err.to_structured_error();
            assert_eq!(se.cause.as_deref(), Some(sentinel));
            assert!(
                !se.message.contains(sentinel),
                "message duplicated cause `{sentinel}`: {}",
                se.message
            );
            assert_eq!(
                se.format_text().matches(sentinel).count(),
                1,
                "formatted text repeated cause `{sentinel}`: {}",
                se.format_text()
            );
        }

        let cli_err = StewardError::cli_usage("unrecognized status flag `--json`");
        assert_eq!(cli_err.code(), "STEWARD_PROTOCOL");
        let cli_se = cli_err.to_structured_error();
        assert_eq!(cli_se.code, "STEWARD_PROTOCOL");
        assert!(!cli_se.retryable);
        assert!(cli_se.hint.contains("subcommand flags"));
        assert!(!cli_se.hint.contains("--help"));
        assert!(!cli_se.hint.contains("transaction encoding"));
        assert!(!cli_err.is_transient());

        let hc_err = StewardError::healthcheck_failed(
            2,
            "healthz returned HTTP 503: degraded sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r",
        );
        assert_eq!(hc_err.code(), "STEWARD_PROTOCOL");
        let hc_se = hc_err.to_structured_error();
        assert_eq!(hc_se.code, "STEWARD_PROTOCOL");
        assert!(hc_se.retryable);
        assert!(hc_se.hint.contains("/v1/healthz"));
        assert!(
            !hc_se
                .format_text()
                .contains("sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r")
        );

        let rec_err = StewardError::reconciliation_halt(
            "interrupted mid-settlement step requires operator reconciliation",
            "turn=2 step_idx=0",
        );
        assert_eq!(rec_err.code(), "STEWARD_PROTOCOL");
        let rec_se = rec_err.to_structured_error();
        assert!(rec_se.hint.contains("league-steward reconcile --data-dir"));
        assert!(rec_se.hint.contains("league-steward status --data-dir"));
        assert!(!rec_se.retryable);

        assert!(StewardError::DrandRelayFailed("timeout".into()).is_transient());
        assert!(StewardError::Protocol("request HTTP timeout after 5s".into()).is_transient());
        assert!(!StewardError::Protocol("bad memo encoding".into()).is_transient());

        let arch_v0 = StewardError::ArchivistIntegrity(
            "unsupported archivist format_version 0 (supported: 1); inspect or restore".into(),
        )
        .to_structured_error();
        assert_eq!(arch_v0.code, "STEWARD_ARCHIVIST_INTEGRITY");
        assert!(arch_v0.hint.contains("restore"));

        let arch_v2 = StewardError::ArchivistIntegrity(
            "unsupported archivist format_version 2 (supported: 1); upgrade league-steward".into(),
        )
        .to_structured_error();
        assert_eq!(arch_v2.code, "STEWARD_ARCHIVIST_INTEGRITY");
        assert!(arch_v2.hint.contains("upgrade league-steward"));

        let store_future = StewardError::Storage(
            "steward store schema version 99 exceeds supported version 1".into(),
        )
        .to_structured_error();
        assert_eq!(store_future.code, "STEWARD_STORAGE");
        assert!(store_future.hint.contains("upgrade league-steward"));
        assert!(store_future.hint.contains("--data-dir"));

        let exhausted = StewardError::exhausted_poll_retry(
            &StewardError::DrandRelayFailed("timeout sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r".into()),
            80,
            80,
        );
        assert_eq!(exhausted.code(), "STEWARD_DRAND_RELAY");
        assert!(exhausted.is_transient());
        let exh_se = exhausted.to_structured_error();
        assert!(exh_se.message.contains("80/80"));
        assert!(exh_se.hint.contains("status"));
        assert!(exh_se.hint.contains("preflight"));
        assert!(exh_se.hint.contains("reconcile"));
        assert!(
            !exh_se
                .format_text()
                .contains("sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r")
        );
    }
}
