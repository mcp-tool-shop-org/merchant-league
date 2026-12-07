//! Production `league-steward` CLI daemon (`serve`, `preflight`, `status`, `cleanup`,
//! `reconcile`, `healthcheck`) designed to run behind Caddy 2 Auto-TLS on a hardened Linux VPS.
//!
//! All CLI parsing, fail-closed security guards (loopback-only bind host, secret-file
//! containment outside `--data-dir` and git repositories, `0600` Unix key files, secret-scrubbed
//! JSON-lines telemetry), crash recovery (`reconcile_on_startup` + automatic 3-wave Phoenix
//! rehydration), and lifecycle orchestration live here so `src/bin/league-steward.rs` remains a
//! thin wrapper and every branch is measured cleanly under `cargo llvm-cov`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use league_core::{
    DRAND_QUICKNET_GENESIS_UNIX, DrandSchedule, SeatIdentity, TableId, TableSpec, Units,
    XRPL_RIPPLE_EPOCH_UNIX, drand_quicknet_round_timestamp,
};
use league_error::{ToStructuredError as _, scrub_secret_text};
use league_ledger::client::{LedgerError, Testnet, Transport, Ureq};
use league_ledger::{TESTNET_NETWORK_ID, TESTNET_REQUIRED_AMENDMENTS};
use league_seat_types::TurnPacePreset;
use league_standalone::client::{StandAlone, StandAloneAccount, StandAloneError};
use league_standalone::{
    GENESIS_ACCOUNT_ADDRESS, STANDALONE_NETWORK_ID, require_loopback_http_url,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xrpl::constants::CryptoAlgorithm;
use xrpl::wallet::Wallet;

use crate::archivist::ArchivistMirror;
use crate::cleanup::{
    CleanupCredentialTarget, CleanupDelegationTarget, CleanupEscrowTarget,
    DEFAULT_RECYCLE_BUFFER_DROPS, SeasonCleanupPlan, SeasonCleanupReport,
    collect_positive_steward_ious_for_seat, compute_sweepable_xrp_drops,
    execute_three_wave_cleanup, query_live_reserve_params_best_effort,
};
use crate::drand::{
    DRAND_DEFAULT_TIMEOUT_MS, DRAND_QUICKNET_CHAIN_HASH_HEX, DrandHttpTransport,
    DrandQuicknetClient, DrandRelayEndpoint, UreqDrandTransport, default_drand_quicknet_relays,
};
use crate::error::StewardError;
use crate::ledger_client::{
    DEFAULT_TARGET_TREASURY_DROPS, FaucetTransport, StewardLedgerClient, TestnetLedgerClient,
    TreasuryPrewarmPolicy, TreasuryPrewarmReport, UreqFaucetTransport, load_ephemeral_treasury,
    prewarm_testnet_treasury, save_ephemeral_treasury, validate_treasury_file_outside_dirs,
};
use crate::reconcile::{
    AccountLinesBalanceSnapshot, ReconcileAction, ReconcileOutcome, ReconcileRequest,
    expected_account_lines_snapshot_from_archivist, reconcile_on_startup,
};
use crate::reserve::{
    DEFAULT_ESCROW_FINISH_FEE_DROPS, DEFAULT_TESTNET_FAUCET_GRANT_DROPS, DROPS_PER_XRP,
    ReserveParams, StewardReservePool,
};
use crate::steward::{GameTableSteward, StewardKeyRing};
use crate::store::{
    PinnedLedgerRecordKind, STEWARD_STORE_SCHEMA_VERSION, StewardStore, TableClockPhase,
    TableClockStateRow, TxIntentTickets, WalCheckpointStats, is_wal_checkpoint_busy_error,
};
use crate::table_server::{
    ARCHIVIST_SNAPSHOT_KEY, ArchivistStoreSnapshot, StewardLoopbackServer, StewardTableConfig,
    StewardTableCoordinator, TableHealthStatus,
};
use crate::testnet_submit::{SubmitPolicy, TestnetSubmitter, XrplRpcClient};

/// Exit code `0`: clean completion.
pub const EXIT_OK: i32 = 0;
/// Exit code `1`: invalid CLI arguments, environment configuration, or fail-closed guard refusal.
pub const EXIT_USER_ERROR: i32 = 1;
/// Exit code `2`: runtime, ledger, storage, or healthcheck failure.
pub const EXIT_RUNTIME_ERROR: i32 = 2;

/// Default loopback host for `serve` (`127.0.0.1`; Caddy 2 owns public TLS on `:443`).
pub const DEFAULT_BIND_HOST: &str = "127.0.0.1";
/// Default loopback HTTP port for `serve` and `healthcheck`.
pub const DEFAULT_PORT: u16 = 8470;
/// Default durable data directory (`steward.sqlite3`, `archivist.json`, `reserve-pool.json`, `meta.json`).
pub const DEFAULT_DATA_DIR: &str = "/var/lib/merchant-league";
/// Default table XRPL keyring path (strictly outside `--data-dir` and git repos).
pub const DEFAULT_KEYRING_FILE: &str = "/etc/merchant-league/keyring.json";
/// Default Testnet Master Treasury seed path (strictly outside `--data-dir` and git repos).
pub const DEFAULT_TREASURY_FILE: &str = "/etc/merchant-league/treasury.json";
/// Default Master Treasury pre-warm target on live public XRPL Testnet (`400 XRP`).
pub const DEFAULT_AUTO_PREWARM_XRP: u64 = DEFAULT_TARGET_TREASURY_DROPS / DROPS_PER_XRP;
/// Default liquid XRP recycle buffer retained per recycled account (`2 XRP`).
pub const DEFAULT_RECYCLE_BUFFER_XRP: u64 = DEFAULT_RECYCLE_BUFFER_DROPS / DROPS_PER_XRP;
/// Default XRPL finality slack added to `turn_period_secs` for Steward turn windows.
pub const TURN_COMMIT_FINALITY_SLACK_SECS: u64 = 120;
/// Maximum future wait budget (in seconds) permitted for blocking live `drand quicknet` fetches.
pub const MAX_DRAND_FUTURE_WAIT_SECS: u64 = 60;

const SQLITE_FILENAME: &str = "steward.sqlite3";
const ARCHIVIST_FILENAME: &str = "archivist.json";
const RESERVE_POOL_FILENAME: &str = "reserve-pool.json";
const META_FILENAME: &str = "meta.json";

/// CLI usage text printed for `--help` / `-h`.
pub const USAGE_TEXT: &str = "\
Usage:
  league-steward serve [options]
  league-steward preflight [--treasury-file <path>] [--prewarm-xrp <u64>]
  league-steward status [--data-dir <path>]
  league-steward cleanup [--data-dir <path>] [--keyring-file <path>]
                         [--treasury-file <path>] [--backend <testnet|standalone>]
                         [--rpc-url <url>] [--dry-run] [--recycle-buffer-xrp <u64>]
  league-steward reconcile [--data-dir <path>] [--keyring-file <path>]
                           [--treasury-file <path>] [--backend <testnet|standalone>]
                           [--rpc-url <url>] [--apply]
  league-steward healthcheck [--url <http://127.0.0.1:8470>] [--retries <u32>]
                             [--retry-delay-ms <u64>] [--timeout-secs <u64>]
  league-steward --help | -h | <subcommand> --help | -h
  league-steward --version | -V | <subcommand> --version | -V

Note: CLI flags override matching STEWARD_* environment variables (except as noted below).

Serve options:
  --bind-host <addr>           Loopback bind address only (127.0.0.1, localhost, or ::1;
                               non-loopback refused because Caddy 2 owns TLS on :443; default
                               127.0.0.1, STEWARD_BIND_HOST)
  --port <u16>                 Loopback HTTP port (0 allocates ephemeral port; default 8470,
                               STEWARD_PORT)
  --backend <testnet|standalone>
                               XRPL backend (default testnet, STEWARD_BACKEND; standalone requires
                               --rpc-url)
  --rpc-url <url>              Plain loopback http://127.0.0.1:<port> or http://localhost:<port>
                               xrpld URL (valid only with --backend standalone; STEWARD_RPC_URL)
  --table-id <u64>             Table identifier >= 1 (default 1, STEWARD_TABLE_ID)
  --seats <4..=6>              Total seats at the table in 4..=6 (default 4, STEWARD_SEATS)
  --human-seats <csv>          Comma-separated human seat indices in 0..<seats>; pass \"\" to enable
                               all-AI seats (default 0,1, STEWARD_HUMAN_SEATS)
  --preset <season|live-club>  Turn-pace preset (season 12h or live-club 10m; default season,
                               STEWARD_PRESET). Transient poll retry bounds scale by schedule:
                               season (>=3600s) up to 720 attempts / 30s max backoff, live-club
                               up to 80 attempts / 15s max backoff, <120s turns up to 120 attempts
                               / 1s max backoff, before exiting with code 2.
  --clock-scale <u32>          Display clock scale >= 1 (default 1, STEWARD_CLOCK_SCALE)
  --layout-seed <u64>          Chiral ring layout seed (default 1, STEWARD_LAYOUT_SEED)
  --data-dir <path>            Durable SQLite WAL + Archivist directory (default
                               /var/lib/merchant-league, STEWARD_DATA_DIR)
  --keyring-file <path>        Table XRPL keyring JSON strictly outside --data-dir & git repos
                               (default /etc/merchant-league/keyring.json, STEWARD_KEYRING_FILE)
  --treasury-file <path>       Testnet Master Treasury JSON strictly outside --data-dir & git repos
                               (default /etc/merchant-league/treasury.json, STEWARD_TREASURY_FILE)
  --auto-prewarm-xrp <u64>     Minimum Master Treasury XRP on Testnet bootstrap; 0 disables
                               auto-faucet top-up and requires --treasury-file to already exist
                               (default 400, STEWARD_AUTO_PREWARM_XRP)
  --max-turns <u8>             Optional >= 1 clean exit after active turn exceeds N
                               (STEWARD_MAX_TURNS)
  --stop-file <path>           Optional sentinel file triggering graceful drain & WAL checkpoint
                               (STEWARD_STOP_FILE)

Preflight options (Testnet RPC, 8 amendments, drand quicknet relays, optional treasury):
  --treasury-file <path>       Optional Master Treasury seed file strictly outside STEWARD_DATA_DIR
                               & git repos (STEWARD_TREASURY_FILE; omitting skips treasury checks
                               instead of defaulting to /etc/merchant-league/treasury.json)
  --prewarm-xrp <u64>          Optional Testnet faucet pre-warm target in XRP >= 50 (requires
                               --treasury-file or STEWARD_TREASURY_FILE)

Status options (offline zero-secret SQLite WAL reader):
  --data-dir <path>            Durable directory containing steward.sqlite3 (default
                               /var/lib/merchant-league, STEWARD_DATA_DIR)

Cleanup options (ordered 3-wave reserve reclamation; zero AccountDelete):
  --data-dir <path>            Durable data directory checked for secret containment (default
                               /var/lib/merchant-league, STEWARD_DATA_DIR)
  --keyring-file <path>        Table XRPL keyring JSON strictly outside --data-dir & git repos
                               (default /etc/merchant-league/keyring.json, STEWARD_KEYRING_FILE)
  --treasury-file <path>       Testnet Master Treasury JSON strictly outside --data-dir & git repos;
                               unused for --backend standalone, which sweeps to the stand-alone
                               genesis account (default /etc/merchant-league/treasury.json,
                               STEWARD_TREASURY_FILE)
  --backend <testnet|standalone>
                               XRPL backend (default testnet, STEWARD_BACKEND)
  --rpc-url <url>              Plain loopback HTTP xrpld URL (required for standalone, forbidden for
                               testnet, STEWARD_RPC_URL)
  --dry-run                    Preview cleanup plan, skipped escrows, IOU clawbacks, and XRP
                               sweeps in JSON without signing or submitting any XRPL transaction
  --recycle-buffer-xrp <u64>   Extra liquid XRP buffer retained per recycled account (default 2)

Reconcile options (5-step SQLite WAL + XRPL crash audit & recovery):
  Note: Default mode is read-only audit. --apply only resubmits in-flight ResubmitExistingBlob
  intents and runs Step-5 completion (ReplaceOuterTicket, ResignSameTickets, and
  StepRejectedPermanent remain halted for manual review; NeedsPhoenixRehydration runs on serve).

  --data-dir <path>            Durable directory containing steward.sqlite3 & archivist.json
                               (default /var/lib/merchant-league, STEWARD_DATA_DIR)
  --keyring-file <path>        Table XRPL keyring JSON strictly outside --data-dir & git repos
                               (default /etc/merchant-league/keyring.json, STEWARD_KEYRING_FILE)
  --treasury-file <path>       Accepted for CLI compatibility but never read or validated by
                               reconcile (default /etc/merchant-league/treasury.json,
                               STEWARD_TREASURY_FILE)
  --backend <testnet|standalone>
                               XRPL backend (default testnet, STEWARD_BACKEND)
  --rpc-url <url>              Plain loopback HTTP xrpld URL (required for standalone, forbidden for
                               testnet, STEWARD_RPC_URL)
  --apply                      Execute idempotent in-flight blob resubmit & Step-5 turn completion

Healthcheck options (loopback HTTP GET /v1/healthz probe):
  Note: Accepts HTTP 200 with \"status\": \"ok\" even when \"degraded\": true (e.g. during poll retries).

  --url <url>                  Plain loopback http://127.0.0.1:<port> or http://localhost:<port>
                               (default http://127.0.0.1:${STEWARD_PORT:-8470})
  --retries <u32>              Total probe attempts >= 1 (default 1)
  --retry-delay-ms <u64>       Delay between failed probe attempts in ms (default 500)
  --timeout-secs <u64>         Per-attempt HTTP timeout in seconds >= 1 (default 5)

Examples:
  league-steward preflight --treasury-file /etc/merchant-league/treasury.json --prewarm-xrp 400
  league-steward serve --backend testnet --table-id 1 --seats 4 --preset season
  league-steward status --data-dir /var/lib/merchant-league
  league-steward reconcile --data-dir /var/lib/merchant-league
  league-steward reconcile --data-dir /var/lib/merchant-league --apply
  league-steward cleanup --data-dir /var/lib/merchant-league --dry-run
  league-steward healthcheck --url http://127.0.0.1:8470 --retries 5 --retry-delay-ms 500

Exit codes:
  0  Clean completion (or --help / --version)
  1  Invalid CLI arguments, STEWARD_* configuration, or fail-closed guard refusal
  2  Runtime, XRPL ledger, SQLite storage, or healthcheck failure
";

/// Target XRPL ledger backend for `serve`, `cleanup`, and `reconcile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonBackend {
    /// Public XRPL Testnet (`network_id == 1`).
    Testnet,
    /// Local stand-alone `xrpld` (`network_id == 21337`, loopback HTTP only).
    Standalone,
}

impl DaemonBackend {
    /// Parse `"testnet"` or `"standalone"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, StewardError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "testnet" => Ok(Self::Testnet),
            "standalone" | "stand-alone" => Ok(Self::Standalone),
            other => Err(StewardError::cli_usage(format!(
                "invalid --backend `{other}` (expected `testnet` or `standalone`)"
            ))),
        }
    }

    /// Expected XRPL `network_id` for this backend.
    #[must_use]
    pub const fn expected_network_id(self) -> u32 {
        match self {
            Self::Testnet => TESTNET_NETWORK_ID,
            Self::Standalone => STANDALONE_NETWORK_ID,
        }
    }
}

/// Configuration for `league-steward serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    /// Validated loopback bind IP (`127.0.0.1` or `::1`; non-loopback is refused fail-closed).
    pub bind_ip: IpAddr,
    /// Loopback HTTP port (`8470` default; `0` allocates an ephemeral port).
    pub port: u16,
    /// Target XRPL backend (`Testnet` or `Standalone`).
    pub backend: DaemonBackend,
    /// Validated loopback HTTP JSON-RPC URL (`Some` iff `backend == Standalone`).
    pub rpc_url: Option<String>,
    /// Table identifier (`>= 1`).
    pub table_id: u64,
    /// Seat count (`4..=6`).
    pub seats: u8,
    /// Sorted, deduplicated human seat indices (`< seats`).
    pub human_seats: Vec<u8>,
    /// Turn pace preset (`SeasonMode` 12h or `LiveClub` 10m).
    pub preset: TurnPacePreset,
    /// Display clock scale metadata (`>= 1`).
    pub clock_scale: u32,
    /// Chiral ring table layout seed.
    pub layout_seed: u64,
    /// Durable state directory holding `steward.sqlite3`, `archivist.json`, `reserve-pool.json`, and `meta.json`.
    pub data_dir: PathBuf,
    /// Table XRPL signing keyring file (strictly outside `data_dir` and git repo).
    pub keyring_file: PathBuf,
    /// Testnet Master Treasury seed file (strictly outside `data_dir` and git repo).
    pub treasury_file: PathBuf,
    /// Minimum Master Treasury XRP ensured on Testnet bootstrap (`0` disables auto-faucet top-up).
    pub auto_prewarm_xrp: u64,
    /// Optional turn cap triggering clean shutdown once `turn > max_turns`.
    pub max_turns: Option<u8>,
    /// Optional sentinel path triggering graceful drain and WAL checkpoint when present.
    pub stop_file: Option<PathBuf>,
}

/// Configuration for `league-steward preflight`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightConfig {
    /// Optional Testnet Master Treasury file path for balance / pre-warm verification.
    pub treasury_file: Option<PathBuf>,
    /// Optional minimum Master Treasury XRP balance to pre-warm via Testnet faucet.
    pub prewarm_xrp: Option<u64>,
}

/// Configuration for `league-steward status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusConfig {
    /// Durable state directory holding `steward.sqlite3`.
    pub data_dir: PathBuf,
}

/// Configuration for `league-steward cleanup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupConfig {
    /// Durable state directory (used for secret-file containment validation).
    pub data_dir: PathBuf,
    /// Table XRPL signing keyring file (strictly outside `data_dir` and git repo).
    pub keyring_file: PathBuf,
    /// Testnet Master Treasury seed file (strictly outside `data_dir` and git repo).
    pub treasury_file: PathBuf,
    /// Target XRPL backend (`Testnet` or `Standalone`).
    pub backend: DaemonBackend,
    /// Validated loopback HTTP JSON-RPC URL (`Some` iff `backend == Standalone`).
    pub rpc_url: Option<String>,
    /// When `true`, query live XRPL state and print a secret-free plan preview without signing or
    /// submitting any XRPL transactions.
    pub dry_run: bool,
    /// Extra liquid XRP buffer retained per recycled account in whole XRP (default `2`).
    pub recycle_buffer_xrp: u64,
}

/// Configuration for `league-steward reconcile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileConfig {
    /// Durable state directory holding `steward.sqlite3`, `archivist.json`, `reserve-pool.json`, and `meta.json`.
    pub data_dir: PathBuf,
    /// Table XRPL signing keyring file (strictly outside `data_dir` and git repo).
    pub keyring_file: PathBuf,
    /// Testnet Master Treasury seed file (strictly outside `data_dir` and git repo).
    pub treasury_file: PathBuf,
    /// Target XRPL backend (`Testnet` or `Standalone`).
    pub backend: DaemonBackend,
    /// Validated loopback HTTP JSON-RPC URL (`Some` iff `backend == Standalone`).
    pub rpc_url: Option<String>,
    /// When `true`, execute idempotent in-flight resubmission (`ResubmitExistingBlob`) and Step-5
    /// turn completion (`TurnCompleted`); otherwise audit read-only (`auto_resubmit_in_flight = false`).
    pub apply: bool,
}

/// Configuration for `league-steward healthcheck`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthcheckConfig {
    /// Validated loopback base URL (`http://127.0.0.1:<port>` or `http://localhost:<port>`).
    pub url: String,
    /// Total health probe attempts before failing (`>= 1`).
    pub retries: u32,
    /// Delay between retry attempts in milliseconds.
    pub retry_delay_ms: u64,
    /// Per-attempt HTTP request timeout in seconds (`>= 1`).
    pub timeout_secs: u64,
}

/// Parsed top-level command for `league-steward`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonCommand {
    /// Print CLI usage and exit `0`.
    Help,
    /// Print `league-steward <version>` and exit `0`.
    Version,
    /// Host or recover a live Game Mode table over loopback HTTP.
    Serve(ServeConfig),
    /// Verify live XRPL Testnet, amendments, `drand quicknet` relays, and optional treasury.
    Preflight(PreflightConfig),
    /// Inspect persisted SQLite WAL coordinator status (zero secrets).
    Status(StatusConfig),
    /// Run ordered 3-wave between-season reserve reclamation (`0` `AccountDelete`).
    Cleanup(CleanupConfig),
    /// Run 5-step SQLite WAL and XRPL ledger crash audit or bounded `--apply` recovery.
    Reconcile(ReconcileConfig),
    /// Probe `GET <loopback-url>/v1/healthz` for readiness.
    Healthcheck(HealthcheckConfig),
}

/// Outcome returned by [`run_serve_with_client`] upon clean shutdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeSummary {
    /// Loopback URL bound by the table server (`http://127.0.0.1:<port>`).
    pub base_url: String,
    /// `true` when resumed from existing SQLite WAL + Archivist state.
    pub resumed: bool,
    /// `true` when startup reconciliation detected a ledger wipe and ran 3-wave Phoenix recovery.
    pub phoenix_rehydrated: bool,
    /// Table identifier.
    pub table_id: u64,
    /// Active XRPL `network_id`.
    pub network_id: u32,
    /// Final turn observed at clean shutdown.
    pub final_turn: u8,
    /// Whether the season was completed at clean shutdown.
    pub completed: bool,
    /// Number of joined seats at clean shutdown.
    pub seats_joined: usize,
}

/// Reachability probe outcome for one League of Entropy `drand quicknet` relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrandRelayProbe {
    /// Relay origin URL.
    pub base_url: String,
    /// Relay API version label (`"v2"` or `"v1"`).
    pub api_version: String,
    /// `true` when `/info` returned HTTP `200` and matched `DRAND_QUICKNET_CHAIN_HASH_HEX`.
    pub reachable: bool,
    /// HTTP status code, if a response arrived.
    pub status: Option<u16>,
    /// Scrubbed diagnostic note when `reachable == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Optional Master Treasury status summary emitted by `preflight` (zero seeds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreasuryStatusReport {
    /// Classic XRPL `r...` address of the Master Treasury.
    pub address: String,
    /// Validated XRP balance in drops (`0` if account is not yet funded on ledger).
    pub balance_drops: u64,
    /// Optional pre-warm execution summary when `--prewarm-xrp` was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prewarm: Option<TreasuryPrewarmReport>,
}

/// Secret-free JSON report printed by `league-steward preflight`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    /// `"ok"` when XRPL Testnet, all 8 amendments, and `>= 1` `drand quicknet` relay passed.
    pub status: String,
    /// Verified XRPL `network_id` (`1` = public Testnet).
    pub network_id: u32,
    /// Active Testnet RPC endpoint URL.
    pub active_rpc_url: String,
    /// Latest validated ledger sequence.
    pub validated_ledger_index: u64,
    /// `complete_ledgers` range reported by the primary node.
    pub complete_ledgers: String,
    /// All 8 required amendments verified enabled.
    pub amendments_enabled: Vec<String>,
    /// Per-relay `drand quicknet` `/info` probe results.
    pub drand_relays: Vec<DrandRelayProbe>,
    /// Number of reachable verified `drand quicknet` relays (`>= 1`).
    pub drand_relays_ok: usize,
    /// Optional Master Treasury balance / pre-warm report (zero seeds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub treasury: Option<TreasuryStatusReport>,
}

/// Secret-free summary of a persisted XRPL settlement intent returned inside [`DaemonStatusReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonTxIntentSummary {
    /// Settlement step index within the active turn (`0` CommitWave, `1` RevealWave, `10+seat` Delegate, `100` Sweep).
    pub step_idx: u32,
    /// XRPL transaction type or settlement step label (e.g. `"CommitWave"`, `"RevealWave"`, `"Delegate"`, `"Sweep"`).
    pub tx_kind: String,
    /// Current persisted intent lifecycle status (`"Prepared"`, `"Submitted"`, `"ValidatedSuccess"`, `"RejectedPermanent"`, ...).
    pub status: String,
    /// `LastLedgerSequence` upper bound recorded on this intent.
    pub last_ledger_seq: u32,
    /// Locally pre-computed uppercase 64-hex outer transaction hash (`precomputed_outer_hash`).
    pub precomputed_outer_hash: String,
}

/// Secret-free JSON status report printed by `league-steward status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusReport {
    /// Hosted table identifier.
    pub table_id: u64,
    /// Active turn (`1..=32`).
    pub turn: u8,
    /// Active coordinator phase (`TalkAndMarket`, `Settling`, `Completed`, ...).
    pub phase: String,
    /// Validated XRPL ledger index when the active turn opened.
    pub open_ledger_index: u64,
    /// Highest validated XRPL ledger index observed by the persisted coordinator.
    #[serde(default)]
    pub last_validated_ledger_index: u64,
    /// Cancel-lock cutoff UTC Unix timestamp.
    pub t_cancel_lock_unix: u64,
    /// Commit-close cutoff UTC Unix timestamp.
    pub t_commit_close_unix: u64,
    /// Early-advance commit-close cutoff UTC Unix timestamp, if all seats submitted early.
    pub effective_t_commit_close_unix: Option<u64>,
    /// Next unreleased 1-based discrete whisper tick.
    pub next_whisper_tick: u8,
    /// Seats with a bound Ed25519 session public key.
    pub seats_registered: usize,
    /// Total seats recorded in SQLite.
    pub seat_count: usize,
    /// Persisted Phase-2 bundles for the active turn.
    pub bundles_for_turn: usize,
    /// Persisted XRPL settlement intents for the active turn.
    pub tx_intents_for_turn: usize,
    /// Secret-free active-turn settlement intent summaries (`signed_blob` omitted).
    #[serde(default)]
    pub tx_intents: Vec<DaemonTxIntentSummary>,
}

/// Secret-free JSON summary printed by `league-steward cleanup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonCleanupReport {
    /// Ordered 3-wave seat & contract cleanup report (`account_deletes_submitted == 0`).
    pub cleanup: SeasonCleanupReport,
    /// Additional excess liquid XRP drops reclaimed from the Steward Authority account.
    pub steward_xrp_swept_drops: u64,
    /// Combined drops reclaimed from seats, regents, and Steward back to `treasury_address`.
    pub total_xrp_swept_drops: u64,
    /// Destination Master Treasury classic `r...` address.
    pub treasury_address: String,
}

/// Unexpired escrow skipped during cleanup planning because `validated_close_time <= CancelAfter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupSkippedEscrow {
    /// Account owning the escrow (`Owner`).
    pub owner_address: String,
    /// Escrow `CancelAfter` timestamp in Ripple epoch seconds.
    pub cancel_after_ripple: u64,
    /// Current validated ledger `close_time` in Ripple epoch seconds.
    pub validated_close_time_ripple: u64,
}

/// Positive Steward-issued IOU balance queued for Wave-3 issuer `Clawback` under `--dry-run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPlannedClawback {
    /// Seated XRPL classic address holding positive Steward-issued IOUs.
    pub seat_address: String,
    /// XRPL currency code (`MKT`, `R00`, ...).
    pub currency: String,
    /// Current positive balance in integer milli-units.
    pub balance_milli: Units,
}

/// Projected excess liquid XRP sweep for one account under `cleanup --dry-run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupProjectedSweep {
    /// Classic XRPL `r...` account address.
    pub account_address: String,
    /// Account role (`"seat"`, `"regent"`, or `"steward"`).
    pub role: String,
    /// Observed validated XRP balance in drops (`0` if unfunded or self-treasury skipped).
    pub balance_drops: u64,
    /// Observed `OwnerCount` on ledger.
    pub owner_count: u64,
    /// Projected excess liquid drops sweepable above reserve + recycle buffer + fee headroom.
    pub projected_sweepable_drops: u64,
}

/// Secret-free JSON preview printed by `league-steward cleanup --dry-run` (zero XRPL mutations).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonCleanupDryRunReport {
    /// Always `true`: confirms no XRPL transactions were signed or submitted.
    pub dry_run: bool,
    /// Destination Master Treasury classic `r...` address.
    pub treasury_address: String,
    /// Calibrated live ledger reserve and fee parameters resolved via `server_info`.
    pub reserve_params: ReserveParams,
    /// Liquid XRP recycle buffer retained per account in drops.
    pub recycle_buffer_drops: u64,
    /// Planned Wave 1 & Wave 2 cleanup targets and reserve parameters.
    pub plan: SeasonCleanupPlan,
    /// Unexpired escrows skipped because `CancelAfter` has not yet elapsed.
    pub skipped_unexpired_escrows: Vec<CleanupSkippedEscrow>,
    /// Per-seat positive IOU balances slated for Wave-3 `Clawback`.
    pub positive_iou_clawbacks: Vec<CleanupPlannedClawback>,
    /// Projected excess liquid XRP sweeps per seat, regent, and Steward account.
    pub projected_account_sweeps: Vec<CleanupProjectedSweep>,
    /// Sum of `projected_sweepable_drops` across all inspected accounts.
    pub projected_total_xrp_swept_drops: u64,
    /// Always `0`: `--dry-run` never signs or submits XRPL transactions.
    pub tx_submitted: usize,
}

/// Secret-free JSON summary of a [`ReconcileAction`] emitted by `league-steward reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action_kind", rename_all = "snake_case")]
pub enum DaemonReconcileActionSummary {
    /// In-flight candidate (`L_val <= last_ledger_seq`) awaiting validation or `--apply` resubmit.
    ResubmitExistingBlob {
        /// Byte length of preserved signed tx blob (raw hex blob omitted).
        signed_blob_bytes: usize,
        /// Original `LastLedgerSequence` upper bound.
        last_ledger_seq: u32,
        /// Latest validated ledger sequence observed (`<= last_ledger_seq`).
        observed_validated_ledger: u64,
        /// `true` when `--apply` submitted `signed_blob` idempotently during this run.
        resubmitted: bool,
        /// Preliminary XRPL `engine_result` returned by `submit`, if `resubmitted == true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        preliminary_result: Option<String>,
    },
    /// Outer `BatchV1_1` reverted inner legs (`tfAllOrNothing`); replace outer ticket preserving inner legs.
    ReplaceOuterTicket {
        /// Validated outer `Batch` transaction hash recorded in `reverted_outer_hashes`.
        reverted_outer_hash: String,
        /// Consumed outer `TicketSequence`, if ticketed.
        burned_outer_ticket: Option<u32>,
        /// Unconsumed inner `TicketSequence` assignments preserved verbatim.
        preserved_inner_tickets: Vec<u32>,
        /// Pre-computed inner hashes preserved verbatim.
        preserved_inner_hashes: Vec<String>,
    },
    /// All candidates expired cleanly (`tefMAX_LEDGER`, zero tickets burned); re-sign with identical tickets.
    ResignSameTickets {
        /// Recommended next `LastLedgerSequence` (`L_val + 6`).
        next_lls: u32,
        /// Preserved outer `TicketSequence` (`None` if sequence-based).
        outer_ticket: Option<u32>,
        /// Preserved inner `TicketSequence` assignments.
        inner_tickets: Vec<u32>,
        /// Preserved pre-computed inner hashes.
        inner_hashes: Vec<String>,
        /// Latest validated ledger sequence `L_val`.
        observed_validated_ledger: u64,
    },
}

/// Secret-free JSON summary of a [`ReconcileOutcome`] emitted by `league-steward reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DaemonReconcileOutcomeSummary {
    /// Detected XRPL ledger wipe, rewind, or missing Steward account (`NeedsPhoenixRehydration`).
    NeedsPhoenixRehydration {
        /// Stable wipe code identifier.
        wipe_code: String,
        /// Scrubbed diagnostic description of the detected wipe signal.
        detail: String,
        /// Secret-free next-step operator guidance for this outcome.
        hint: String,
    },
    /// Persisted coordinator state is consistent and ready to resume (`IdleReady`).
    IdleReady {
        /// Active turn (`1..=32`).
        turn: u8,
        /// Persisted coordinator phase.
        phase: String,
        /// Validated ledger sequence verified during audit.
        observed_validated_ledger: u64,
        /// Secret-free next-step operator guidance for this outcome.
        hint: String,
    },
    /// First incomplete settlement step requires caller action (`NeedsAction`).
    NeedsAction {
        /// Active turn (`1..=32`).
        turn: u8,
        /// First incomplete `step_idx`.
        step_idx: u32,
        /// XRPL transaction type label.
        tx_kind: String,
        /// Persisted intent metadata (`precomputed_outer_hash`, `last_ledger_seq`, `status`), if present.
        #[serde(skip_serializing_if = "Option::is_none")]
        tx_intent: Option<DaemonTxIntentSummary>,
        /// Bound outer and inner `TicketSequence` assignments for this intent, if present.
        #[serde(skip_serializing_if = "Option::is_none")]
        tickets: Option<TxIntentTickets>,
        /// Candidate outer transaction hashes recorded for this intent.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidate_outer_hashes: Vec<String>,
        /// Exact idempotent action summary.
        action: DaemonReconcileActionSummary,
        /// Secret-free next-step operator guidance tailored to `action`.
        hint: String,
    },
    /// Step validated permanently with non-`tesSUCCESS` result (`StepRejectedPermanent`).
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
        /// Secret-free next-step operator guidance for this permanent rejection.
        hint: String,
    },
    /// Step 5 parity gate passed, clock transitioned, and WAL checkpoint succeeded (`TurnCompleted`).
    TurnCompleted {
        /// Completed turn (`1..=32`).
        completed_turn: u8,
        /// Newly opened turn (`None` when season closed).
        next_turn: Option<u8>,
        /// Validated ledger index anchoring completion / next turn open.
        settled_ledger_index: u64,
        /// SQLite `PRAGMA wal_checkpoint(TRUNCATE)` result.
        wal_checkpoint: WalCheckpointStats,
        /// Secret-free next-step operator guidance for this outcome.
        hint: String,
    },
}

/// Secret-free JSON report printed by `league-steward reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonReconcileReport {
    /// Hosted table identifier.
    pub table_id: u64,
    /// Active XRPL `network_id`.
    pub network_id: u32,
    /// `true` when executed with `--apply`; `false` in default audit mode.
    pub apply: bool,
    /// Structured reconciliation outcome.
    pub result: DaemonReconcileOutcomeSummary,
}

const STEWARD_KEYRING_FORMAT_VERSION: u32 = 1;
const DAEMON_META_FORMAT_VERSION: u32 = 1;

const fn default_format_version_v1() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
struct StewardKeyringDiskJson {
    #[serde(default = "default_format_version_v1")]
    format_version: u32,
    network_id: u32,
    table_id: u64,
    steward_address: String,
    steward_seed: String,
    seat_addresses: Vec<String>,
    seat_seeds: Vec<String>,
    regent_addresses: Vec<Option<String>>,
    regent_seeds: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DaemonMetaJson {
    #[serde(default = "default_format_version_v1")]
    format_version: u32,
    table_id: u64,
    network_id: u32,
    preset: TurnPacePreset,
    clock_scale: u32,
    layout_seed: u64,
    seat_count: u8,
    human_seats: Vec<u8>,
    steward_address: String,
    seat_addresses: Vec<String>,
    boot_ledger_index: u64,
    last_observed_ledger: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_genesis_hash: Option<String>,
}

/// Validates that `raw` is strictly a loopback bind host (`127.0.0.1`, `localhost`, or `::1`),
/// failing closed on `0.0.0.0`, `::`, private LAN IPs, public IPs, or remote hostnames.
pub fn validate_loopback_bind_host(raw: &str) -> Result<IpAddr, StewardError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StewardError::cli_usage(
            "empty --bind-host; league-steward binds loopback only because Caddy 2 owns public TLS termination on :443",
        ));
    }
    if trimmed.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip: IpAddr = unbracketed.parse().map_err(|_| {
        StewardError::cli_usage(format!(
            "refusing non-loopback --bind-host `{trimmed}`; league-steward only binds loopback (127.0.0.1 / ::1) because Caddy 2 owns public TLS termination on :443"
        ))
    })?;
    if !ip.is_loopback() {
        return Err(StewardError::cli_usage(format!(
            "refusing non-loopback --bind-host `{ip}`; league-steward only binds loopback (127.0.0.1 / ::1) because Caddy 2 owns public TLS termination on :443"
        )));
    }
    Ok(ip)
}

fn detect_git_repo_root(start: &Path) -> Option<PathBuf> {
    for anc in start.ancestors() {
        if anc.join(".git").exists() {
            return Some(anc.to_path_buf());
        }
    }
    None
}

/// Fail-closed containment guard verifying `secret_path` lies strictly outside `data_dir`,
/// the active git repository (if any), and any `extra_forbidden` roots so XRPL seeds never
/// co-locate with SQLite WAL backups or version control.
pub fn validate_secret_file_path(
    label: &str,
    secret_path: &Path,
    data_dir: Option<&Path>,
    extra_forbidden: &[&Path],
) -> Result<PathBuf, StewardError> {
    if secret_path.as_os_str().is_empty() {
        return Err(StewardError::cli_usage(format!(
            "{label} must not be empty"
        )));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| StewardError::Protocol(format!("resolve current directory failed: {e}")))?;
    let mut forbidden_owned: Vec<PathBuf> = Vec::new();
    if let Some(dir) = data_dir {
        let abs_dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            cwd.join(dir)
        };
        forbidden_owned.push(abs_dir);
    }
    if let Some(repo_root) = detect_git_repo_root(&cwd) {
        forbidden_owned.push(repo_root);
    }
    for &root in extra_forbidden {
        let abs_root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            cwd.join(root)
        };
        forbidden_owned.push(abs_root);
    }
    let refs: Vec<&Path> = forbidden_owned.iter().map(PathBuf::as_path).collect();
    validate_treasury_file_outside_dirs(secret_path, &refs).map_err(|_| {
        StewardError::cli_usage(format!(
            "refusing {label} inside --data-dir or git repository; place XRPL seeds in a dedicated 0700 secrets directory (e.g. /etc/merchant-league/) separate from SQLite WAL backups"
        ))
    })
}

fn parse_preset_value(raw: &str) -> Result<TurnPacePreset, StewardError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "season" | "season-mode" | "season_mode" => Ok(TurnPacePreset::SeasonMode),
        "live-club" | "live_club" | "live" => Ok(TurnPacePreset::LiveClub),
        other => Err(StewardError::cli_usage(format!(
            "invalid --preset `{other}` (expected `season` or `live-club`)"
        ))),
    }
}

fn parse_human_seats_csv(raw: &str, seat_count: u8) -> Result<Vec<u8>, StewardError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut set = BTreeSet::new();
    for part in trimmed.split(',') {
        let tok = part.trim();
        if tok.is_empty() {
            return Err(StewardError::cli_usage(format!(
                "invalid --human-seats `{raw}`: empty entry"
            )));
        }
        let seat: u8 = tok.parse().map_err(|_| {
            StewardError::cli_usage(format!(
                "invalid --human-seats entry `{tok}` (expected integer in 0..{seat_count})"
            ))
        })?;
        if seat >= seat_count {
            return Err(StewardError::cli_usage(format!(
                "--human-seats entry {seat} out of range for --seats {seat_count}"
            )));
        }
        set.insert(seat);
    }
    Ok(set.into_iter().collect())
}

fn split_flag_token(tok: &str) -> (&str, Option<&str>) {
    match tok.split_once('=') {
        Some((flag, val)) => (flag, Some(val)),
        None => (tok, None),
    }
}

fn take_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    tokens: &'a [String],
    idx: usize,
) -> Result<(&'a str, usize), StewardError> {
    match inline {
        Some(v) => Ok((v, 1)),
        None => match tokens.get(idx + 1) {
            Some(v) => Ok((v.as_str(), 2)),
            None => Err(StewardError::cli_usage(format!("{flag} requires a value"))),
        },
    }
}

fn split_subcommand_flag_token<'a>(
    subcommand: &str,
    known_value_flags: &[&str],
    known_bool_flags: &[&str],
    tokens: &'a [String],
    idx: usize,
) -> Result<(&'a str, Option<&'a str>, usize), StewardError> {
    let raw = tokens[idx].as_str();
    let (flag, inline) = split_flag_token(raw);
    if !flag.starts_with('-') {
        return Err(StewardError::cli_usage(format!(
            "unexpected positional argument `{raw}` for `{subcommand}` (options must use `--flag <value>`)"
        )));
    }
    if known_bool_flags.contains(&flag) {
        if let Some(v) = inline {
            return Err(StewardError::cli_usage(format!(
                "`{flag}` is a boolean flag and does not take a value (`{v}`)"
            )));
        }
        return Ok((flag, None, 1));
    }
    if !known_value_flags.contains(&flag) {
        return Err(StewardError::cli_usage(format!(
            "unrecognized {subcommand} flag `{flag}`"
        )));
    }
    let (val, step) = take_flag_value(flag, inline, tokens, idx)?;
    Ok((flag, Some(val), step))
}

fn parse_subcommand_flag_token<'a>(
    subcommand: &str,
    known_flags: &[&str],
    tokens: &'a [String],
    idx: usize,
) -> Result<(&'a str, &'a str, usize), StewardError> {
    let (flag, val_opt, step) =
        split_subcommand_flag_token(subcommand, known_flags, &[], tokens, idx)?;
    let val = val_opt.unwrap_or_default();
    Ok((flag, val, step))
}

fn env_non_empty<E>(env_reader: &mut E, key: &str) -> Option<String>
where
    E: FnMut(&str) -> Option<String>,
{
    env_reader(key).and_then(|v| {
        let t = v.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_owned())
        }
    })
}

/// Parses CLI arguments and `STEWARD_*` environment fallbacks into a validated [`DaemonCommand`].
pub fn parse_cli_args<E>(args: &[String], mut env_reader: E) -> Result<DaemonCommand, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    if args.is_empty() {
        return Err(StewardError::cli_usage(
            "missing subcommand (expected `serve`, `preflight`, `status`, `cleanup`, `reconcile`, `healthcheck`, `--help`, or `--version`)",
        ));
    }
    let first = args[0].as_str();
    match first {
        "-h" | "--help" | "help" => return Ok(DaemonCommand::Help),
        "-V" | "--version" | "version" => return Ok(DaemonCommand::Version),
        _ => {}
    }
    if args[1..]
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        return Ok(DaemonCommand::Help);
    }
    if args[1..]
        .iter()
        .any(|a| matches!(a.as_str(), "-V" | "--version"))
    {
        return Ok(DaemonCommand::Version);
    }

    match first {
        "serve" => parse_serve_args(&args[1..], &mut env_reader).map(DaemonCommand::Serve),
        "preflight" => {
            parse_preflight_args(&args[1..], &mut env_reader).map(DaemonCommand::Preflight)
        }
        "status" => parse_status_args(&args[1..], &mut env_reader).map(DaemonCommand::Status),
        "cleanup" => parse_cleanup_args(&args[1..], &mut env_reader).map(DaemonCommand::Cleanup),
        "reconcile" => {
            parse_reconcile_args(&args[1..], &mut env_reader).map(DaemonCommand::Reconcile)
        }
        "healthcheck" => {
            parse_healthcheck_args(&args[1..], &mut env_reader).map(DaemonCommand::Healthcheck)
        }
        other => Err(StewardError::cli_usage(format!(
            "unknown subcommand `{other}` (expected `serve`, `preflight`, `status`, `cleanup`, `reconcile`, or `healthcheck`)"
        ))),
    }
}

fn parse_steward_port_env<E>(env_reader: &mut E) -> Result<u16, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    match env_non_empty(env_reader, "STEWARD_PORT") {
        Some(v) => v.parse::<u16>().map_err(|_| {
            StewardError::cli_usage(format!("invalid STEWARD_PORT `{v}` (expected u16)"))
        }),
        None => Ok(DEFAULT_PORT),
    }
}

const SERVE_FLAGS: &[&str] = &[
    "--bind-host",
    "--port",
    "--backend",
    "--rpc-url",
    "--table-id",
    "--seats",
    "--human-seats",
    "--preset",
    "--clock-scale",
    "--layout-seed",
    "--data-dir",
    "--keyring-file",
    "--treasury-file",
    "--auto-prewarm-xrp",
    "--max-turns",
    "--stop-file",
];

fn parse_serve_args<E>(tokens: &[String], env_reader: &mut E) -> Result<ServeConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut bind_host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut backend: Option<DaemonBackend> = None;
    let mut rpc_url: Option<String> = None;
    let mut table_id: Option<u64> = None;
    let mut seats: Option<u8> = None;
    let mut human_seats_raw: Option<String> = None;
    let mut preset: Option<TurnPacePreset> = None;
    let mut clock_scale: Option<u32> = None;
    let mut layout_seed: Option<u64> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut keyring_file: Option<PathBuf> = None;
    let mut treasury_file: Option<PathBuf> = None;
    let mut auto_prewarm_xrp: Option<u64> = None;
    let mut max_turns: Option<u8> = None;
    let mut stop_file: Option<PathBuf> = None;

    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val, step) = parse_subcommand_flag_token("serve", SERVE_FLAGS, tokens, idx)?;
        match flag {
            "--bind-host" => bind_host = Some(val.to_owned()),
            "--port" => {
                port = Some(val.parse::<u16>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --port `{val}` (expected u16)"))
                })?);
            }
            "--backend" => backend = Some(DaemonBackend::parse(val)?),
            "--rpc-url" => rpc_url = Some(val.to_owned()),
            "--table-id" => {
                table_id = Some(val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --table-id `{val}` (expected u64)"))
                })?);
            }
            "--seats" => {
                seats = Some(val.parse::<u8>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --seats `{val}` (expected 4..=6)"))
                })?);
            }
            "--human-seats" => human_seats_raw = Some(val.to_owned()),
            "--preset" => preset = Some(parse_preset_value(val)?),
            "--clock-scale" => {
                clock_scale = Some(val.parse::<u32>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --clock-scale `{val}` (expected u32)"))
                })?);
            }
            "--layout-seed" => {
                layout_seed = Some(val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --layout-seed `{val}` (expected u64)"))
                })?);
            }
            "--data-dir" => data_dir = Some(PathBuf::from(val)),
            "--keyring-file" => keyring_file = Some(PathBuf::from(val)),
            "--treasury-file" => treasury_file = Some(PathBuf::from(val)),
            "--auto-prewarm-xrp" => {
                auto_prewarm_xrp = Some(val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!(
                        "invalid --auto-prewarm-xrp `{val}` (expected u64)"
                    ))
                })?);
            }
            "--max-turns" => {
                max_turns = Some(val.parse::<u8>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --max-turns `{val}` (expected u8)"))
                })?);
            }
            "--stop-file" => stop_file = Some(PathBuf::from(val)),
            other => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized serve flag `{other}`"
                )));
            }
        }
        idx += step;
    }

    let bind_host_str = bind_host
        .or_else(|| env_non_empty(env_reader, "STEWARD_BIND_HOST"))
        .unwrap_or_else(|| DEFAULT_BIND_HOST.to_owned());
    let bind_ip = validate_loopback_bind_host(&bind_host_str)?;

    let port = match port {
        Some(p) => p,
        None => parse_steward_port_env(env_reader)?,
    };

    let backend = match backend {
        Some(b) => b,
        None => match env_non_empty(env_reader, "STEWARD_BACKEND") {
            Some(v) => DaemonBackend::parse(&v)?,
            None => DaemonBackend::Testnet,
        },
    };

    let rpc_url_raw = rpc_url.or_else(|| env_non_empty(env_reader, "STEWARD_RPC_URL"));
    let rpc_url = match (backend, rpc_url_raw) {
        (DaemonBackend::Testnet, Some(_)) => {
            return Err(StewardError::cli_usage(
                "--rpc-url is only valid with --backend standalone; Testnet uses league-ledger's pinned Testnet failover pool",
            ));
        }
        (DaemonBackend::Testnet, None) => None,
        (DaemonBackend::Standalone, None) => {
            return Err(StewardError::cli_usage(
                "--backend standalone requires --rpc-url (e.g. http://127.0.0.1:5005)",
            ));
        }
        (DaemonBackend::Standalone, Some(url)) => {
            let norm = require_loopback_http_url(&url)
                .map_err(|e| StewardError::cli_usage(format!("invalid --rpc-url: {e}")))?;
            Some(norm)
        }
    };

    let table_id = match table_id {
        Some(v) => v,
        None => match env_non_empty(env_reader, "STEWARD_TABLE_ID") {
            Some(v) => v.parse::<u64>().map_err(|_| {
                StewardError::cli_usage(format!("invalid STEWARD_TABLE_ID `{v}` (expected u64)"))
            })?,
            None => 1,
        },
    };
    if table_id == 0 {
        return Err(StewardError::cli_usage("--table-id must be >= 1"));
    }

    let seats = match seats {
        Some(v) => v,
        None => match env_non_empty(env_reader, "STEWARD_SEATS") {
            Some(v) => v.parse::<u8>().map_err(|_| {
                StewardError::cli_usage(format!("invalid STEWARD_SEATS `{v}` (expected 4..=6)"))
            })?,
            None => 4,
        },
    };
    if !(4..=6).contains(&seats) {
        return Err(StewardError::cli_usage(format!(
            "--seats must be 4..=6, got {seats}"
        )));
    }

    let human_seats_str = human_seats_raw
        .or_else(|| env_reader("STEWARD_HUMAN_SEATS"))
        .unwrap_or_else(|| "0,1".to_owned());
    let human_seats = parse_human_seats_csv(&human_seats_str, seats)?;

    let preset = match preset {
        Some(p) => p,
        None => match env_non_empty(env_reader, "STEWARD_PRESET") {
            Some(v) => parse_preset_value(&v)?,
            None => TurnPacePreset::SeasonMode,
        },
    };

    let clock_scale = match clock_scale {
        Some(v) => v,
        None => match env_non_empty(env_reader, "STEWARD_CLOCK_SCALE") {
            Some(v) => v.parse::<u32>().map_err(|_| {
                StewardError::cli_usage(format!("invalid STEWARD_CLOCK_SCALE `{v}` (expected u32)"))
            })?,
            None => 1,
        },
    };
    if clock_scale == 0 {
        return Err(StewardError::cli_usage("--clock-scale must be >= 1"));
    }

    let layout_seed = match layout_seed {
        Some(v) => v,
        None => match env_non_empty(env_reader, "STEWARD_LAYOUT_SEED") {
            Some(v) => v.parse::<u64>().map_err(|_| {
                StewardError::cli_usage(format!("invalid STEWARD_LAYOUT_SEED `{v}` (expected u64)"))
            })?,
            None => 1,
        },
    };

    let data_dir = data_dir
        .or_else(|| env_non_empty(env_reader, "STEWARD_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    let keyring_file = keyring_file
        .or_else(|| env_non_empty(env_reader, "STEWARD_KEYRING_FILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_KEYRING_FILE));
    let treasury_file = treasury_file
        .or_else(|| env_non_empty(env_reader, "STEWARD_TREASURY_FILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TREASURY_FILE));

    let auto_prewarm_xrp = match auto_prewarm_xrp {
        Some(v) => v,
        None => match env_non_empty(env_reader, "STEWARD_AUTO_PREWARM_XRP") {
            Some(v) => v.parse::<u64>().map_err(|_| {
                StewardError::cli_usage(format!(
                    "invalid STEWARD_AUTO_PREWARM_XRP `{v}` (expected u64)"
                ))
            })?,
            None => DEFAULT_AUTO_PREWARM_XRP,
        },
    };

    let max_turns = match max_turns {
        Some(v) => Some(v),
        None => match env_non_empty(env_reader, "STEWARD_MAX_TURNS") {
            Some(v) => Some(v.parse::<u8>().map_err(|_| {
                StewardError::cli_usage(format!("invalid STEWARD_MAX_TURNS `{v}` (expected u8)"))
            })?),
            None => None,
        },
    };
    if let Some(0) = max_turns {
        return Err(StewardError::cli_usage("--max-turns must be >= 1"));
    }

    let stop_file =
        stop_file.or_else(|| env_non_empty(env_reader, "STEWARD_STOP_FILE").map(PathBuf::from));

    // Fail-closed containment check on both secret files before touching disk or network.
    let _ = validate_secret_file_path("--keyring-file", &keyring_file, Some(&data_dir), &[])?;
    let _ = validate_secret_file_path("--treasury-file", &treasury_file, Some(&data_dir), &[])?;

    Ok(ServeConfig {
        bind_ip,
        port,
        backend,
        rpc_url,
        table_id,
        seats,
        human_seats,
        preset,
        clock_scale,
        layout_seed,
        data_dir,
        keyring_file,
        treasury_file,
        auto_prewarm_xrp,
        max_turns,
        stop_file,
    })
}

const PREFLIGHT_FLAGS: &[&str] = &["--treasury-file", "--prewarm-xrp"];

fn parse_preflight_args<E>(
    tokens: &[String],
    env_reader: &mut E,
) -> Result<PreflightConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut treasury_file: Option<PathBuf> = None;
    let mut prewarm_xrp: Option<u64> = None;
    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val, step) =
            parse_subcommand_flag_token("preflight", PREFLIGHT_FLAGS, tokens, idx)?;
        match flag {
            "--treasury-file" => treasury_file = Some(PathBuf::from(val)),
            "--prewarm-xrp" => {
                prewarm_xrp = Some(val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --prewarm-xrp `{val}` (expected u64)"))
                })?);
            }
            other => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized preflight flag `{other}`"
                )));
            }
        }
        idx += step;
    }

    let treasury_file = treasury_file
        .or_else(|| env_non_empty(env_reader, "STEWARD_TREASURY_FILE").map(PathBuf::from));
    if let Some(target) = prewarm_xrp {
        if target < 50 {
            return Err(StewardError::cli_usage("--prewarm-xrp must be >= 50"));
        }
        if treasury_file.is_none() {
            return Err(StewardError::cli_usage(
                "--prewarm-xrp requires --treasury-file (or STEWARD_TREASURY_FILE)",
            ));
        }
    }
    if let Some(ref tf) = treasury_file {
        let data_dir_opt = env_non_empty(env_reader, "STEWARD_DATA_DIR").map(PathBuf::from);
        let _ = validate_secret_file_path("--treasury-file", tf, data_dir_opt.as_deref(), &[])?;
    }
    Ok(PreflightConfig {
        treasury_file,
        prewarm_xrp,
    })
}

const STATUS_FLAGS: &[&str] = &["--data-dir"];

fn parse_status_args<E>(tokens: &[String], env_reader: &mut E) -> Result<StatusConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut data_dir: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val, step) = parse_subcommand_flag_token("status", STATUS_FLAGS, tokens, idx)?;
        match flag {
            "--data-dir" => data_dir = Some(PathBuf::from(val)),
            other => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized status flag `{other}`"
                )));
            }
        }
        idx += step;
    }
    let data_dir = data_dir
        .or_else(|| env_non_empty(env_reader, "STEWARD_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    Ok(StatusConfig { data_dir })
}

const CLEANUP_FLAGS: &[&str] = &[
    "--data-dir",
    "--keyring-file",
    "--treasury-file",
    "--backend",
    "--rpc-url",
    "--recycle-buffer-xrp",
];
const CLEANUP_BOOL_FLAGS: &[&str] = &["--dry-run"];

const RECONCILE_FLAGS: &[&str] = &[
    "--data-dir",
    "--keyring-file",
    "--treasury-file",
    "--backend",
    "--rpc-url",
];
const RECONCILE_BOOL_FLAGS: &[&str] = &["--apply"];

fn finalize_backend_keyring_dirs<E>(
    data_dir: Option<PathBuf>,
    keyring_file: Option<PathBuf>,
    treasury_file: Option<PathBuf>,
    backend: Option<DaemonBackend>,
    rpc_url: Option<String>,
    validate_treasury_on_testnet: bool,
    env_reader: &mut E,
) -> Result<(PathBuf, PathBuf, PathBuf, DaemonBackend, Option<String>), StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let data_dir = data_dir
        .or_else(|| env_non_empty(env_reader, "STEWARD_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    let keyring_file = keyring_file
        .or_else(|| env_non_empty(env_reader, "STEWARD_KEYRING_FILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_KEYRING_FILE));
    let treasury_file = treasury_file
        .or_else(|| env_non_empty(env_reader, "STEWARD_TREASURY_FILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TREASURY_FILE));
    let backend = match backend {
        Some(b) => b,
        None => match env_non_empty(env_reader, "STEWARD_BACKEND") {
            Some(v) => DaemonBackend::parse(&v)?,
            None => DaemonBackend::Testnet,
        },
    };
    let rpc_url_raw = rpc_url.or_else(|| env_non_empty(env_reader, "STEWARD_RPC_URL"));
    let rpc_url = match (backend, rpc_url_raw) {
        (DaemonBackend::Testnet, Some(_)) => {
            return Err(StewardError::cli_usage(
                "--rpc-url is only valid with --backend standalone",
            ));
        }
        (DaemonBackend::Testnet, None) => None,
        (DaemonBackend::Standalone, None) => {
            return Err(StewardError::cli_usage(
                "--backend standalone requires --rpc-url",
            ));
        }
        (DaemonBackend::Standalone, Some(url)) => {
            let norm = require_loopback_http_url(&url)
                .map_err(|e| StewardError::cli_usage(format!("invalid --rpc-url: {e}")))?;
            Some(norm)
        }
    };

    let _ = validate_secret_file_path("--keyring-file", &keyring_file, Some(&data_dir), &[])?;
    if validate_treasury_on_testnet && backend == DaemonBackend::Testnet {
        let _ = validate_secret_file_path("--treasury-file", &treasury_file, Some(&data_dir), &[])?;
    }
    Ok((data_dir, keyring_file, treasury_file, backend, rpc_url))
}

fn parse_cleanup_args<E>(
    tokens: &[String],
    env_reader: &mut E,
) -> Result<CleanupConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut data_dir: Option<PathBuf> = None;
    let mut keyring_file: Option<PathBuf> = None;
    let mut treasury_file: Option<PathBuf> = None;
    let mut backend: Option<DaemonBackend> = None;
    let mut rpc_url: Option<String> = None;
    let mut dry_run = false;
    let mut recycle_buffer_xrp = DEFAULT_RECYCLE_BUFFER_XRP;

    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val_opt, step) =
            split_subcommand_flag_token("cleanup", CLEANUP_FLAGS, CLEANUP_BOOL_FLAGS, tokens, idx)?;
        match (flag, val_opt) {
            ("--data-dir", Some(val)) => data_dir = Some(PathBuf::from(val)),
            ("--keyring-file", Some(val)) => keyring_file = Some(PathBuf::from(val)),
            ("--treasury-file", Some(val)) => treasury_file = Some(PathBuf::from(val)),
            ("--backend", Some(val)) => backend = Some(DaemonBackend::parse(val)?),
            ("--rpc-url", Some(val)) => rpc_url = Some(val.to_owned()),
            ("--recycle-buffer-xrp", Some(val)) => {
                recycle_buffer_xrp = val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!(
                        "invalid --recycle-buffer-xrp `{val}` (expected u64)"
                    ))
                })?;
                if recycle_buffer_xrp.checked_mul(DROPS_PER_XRP).is_none() {
                    return Err(StewardError::cli_usage(format!(
                        "--recycle-buffer-xrp {recycle_buffer_xrp} overflows drop conversion"
                    )));
                }
            }
            ("--dry-run", None) => dry_run = true,
            (other, _) => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized cleanup flag `{other}`"
                )));
            }
        }
        idx += step;
    }

    let (data_dir, keyring_file, treasury_file, backend, rpc_url) = finalize_backend_keyring_dirs(
        data_dir,
        keyring_file,
        treasury_file,
        backend,
        rpc_url,
        true,
        env_reader,
    )?;

    Ok(CleanupConfig {
        data_dir,
        keyring_file,
        treasury_file,
        backend,
        rpc_url,
        dry_run,
        recycle_buffer_xrp,
    })
}

fn parse_reconcile_args<E>(
    tokens: &[String],
    env_reader: &mut E,
) -> Result<ReconcileConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut data_dir: Option<PathBuf> = None;
    let mut keyring_file: Option<PathBuf> = None;
    let mut treasury_file: Option<PathBuf> = None;
    let mut backend: Option<DaemonBackend> = None;
    let mut rpc_url: Option<String> = None;
    let mut apply = false;

    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val_opt, step) = split_subcommand_flag_token(
            "reconcile",
            RECONCILE_FLAGS,
            RECONCILE_BOOL_FLAGS,
            tokens,
            idx,
        )?;
        match (flag, val_opt) {
            ("--data-dir", Some(val)) => data_dir = Some(PathBuf::from(val)),
            ("--keyring-file", Some(val)) => keyring_file = Some(PathBuf::from(val)),
            ("--treasury-file", Some(val)) => treasury_file = Some(PathBuf::from(val)),
            ("--backend", Some(val)) => backend = Some(DaemonBackend::parse(val)?),
            ("--rpc-url", Some(val)) => rpc_url = Some(val.to_owned()),
            ("--apply", None) => apply = true,
            (other, _) => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized reconcile flag `{other}`"
                )));
            }
        }
        idx += step;
    }

    let (data_dir, keyring_file, treasury_file, backend, rpc_url) = finalize_backend_keyring_dirs(
        data_dir,
        keyring_file,
        treasury_file,
        backend,
        rpc_url,
        false,
        env_reader,
    )?;

    Ok(ReconcileConfig {
        data_dir,
        keyring_file,
        treasury_file,
        backend,
        rpc_url,
        apply,
    })
}

const HEALTHCHECK_FLAGS: &[&str] = &["--url", "--retries", "--retry-delay-ms", "--timeout-secs"];

fn parse_healthcheck_args<E>(
    tokens: &[String],
    env_reader: &mut E,
) -> Result<HealthcheckConfig, StewardError>
where
    E: FnMut(&str) -> Option<String>,
{
    let mut url: Option<String> = None;
    let mut retries: u32 = 1;
    let mut retry_delay_ms: u64 = 500;
    let mut timeout_secs: u64 = 5;

    let mut idx = 0;
    while idx < tokens.len() {
        let (flag, val, step) =
            parse_subcommand_flag_token("healthcheck", HEALTHCHECK_FLAGS, tokens, idx)?;
        match flag {
            "--url" => url = Some(val.to_owned()),
            "--retries" => {
                retries = val.parse::<u32>().map_err(|_| {
                    StewardError::cli_usage(format!(
                        "invalid --retries `{val}` (expected u32 >= 1)"
                    ))
                })?;
            }
            "--retry-delay-ms" => {
                retry_delay_ms = val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --retry-delay-ms `{val}`"))
                })?;
            }
            "--timeout-secs" => {
                timeout_secs = val.parse::<u64>().map_err(|_| {
                    StewardError::cli_usage(format!("invalid --timeout-secs `{val}`"))
                })?;
            }
            other => {
                return Err(StewardError::cli_usage(format!(
                    "unrecognized healthcheck flag `{other}`"
                )));
            }
        }
        idx += step;
    }

    if retries == 0 {
        return Err(StewardError::cli_usage("--retries must be >= 1"));
    }
    if timeout_secs == 0 {
        return Err(StewardError::cli_usage("--timeout-secs must be >= 1"));
    }

    let raw_url = match url {
        Some(u) => u,
        None => format!("http://127.0.0.1:{}", parse_steward_port_env(env_reader)?),
    };
    let normalized = require_loopback_http_url(&raw_url).map_err(|e| {
        StewardError::cli_usage(format!(
            "healthcheck --url must be a plain loopback http://127.0.0.1:<port> URL: {e}"
        ))
    })?;
    Ok(HealthcheckConfig {
        url: normalized.trim_end_matches('/').to_owned(),
        retries,
        retry_delay_ms,
        timeout_secs,
    })
}

static NEXT_ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn atomic_write_bytes(dest: &Path, bytes: &[u8], mode_0600: bool) -> Result<(), StewardError> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| StewardError::Storage(format!("create parent directory failed: {e}")))?;
    }
    let file_name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("state");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NEXT_ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dest.with_file_name(format!(
        ".{file_name}.tmp.{}.{nanos}.{seq}",
        std::process::id()
    ));

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        if mode_0600 {
            opts.mode(0o600);
        }
        opts.open(&tmp_path)
            .map_err(|e| StewardError::Storage(format!("create temp file failed: {e}")))?
    };
    #[cfg(not(unix))]
    let mut file = {
        let _ = mode_0600;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| StewardError::Storage(format!("create temp file failed: {e}")))?
    };

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StewardError::Storage(format!(
            "write/fsync temp file failed: {err}"
        )));
    }
    drop(file);
    #[cfg(unix)]
    if mode_0600 {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StewardError::Storage(format!(
            "atomic rename into {} failed: {err}",
            dest.display()
        )));
    }
    Ok(())
}

fn atomic_write_public_json_bytes(dest: &Path, bytes: &[u8]) -> Result<(), StewardError> {
    let text = String::from_utf8_lossy(bytes);
    crate::store::reject_secret_material("public_json", &text)?;
    atomic_write_bytes(dest, bytes, false)
}

fn generate_and_save_steward_keyring(
    path: &Path,
    data_dir: &Path,
    network_id: u32,
    table_id: u64,
    regent_flags: &[bool],
) -> Result<StewardKeyRing, StewardError> {
    let safe = validate_secret_file_path("--keyring-file", path, Some(data_dir), &[])?;
    let gen_seed = || -> Result<(StandAloneAccount, String), StewardError> {
        let wallet = Wallet::create(Some(CryptoAlgorithm::ED25519)).map_err(|e| {
            StewardError::Protocol(format!("ed25519 wallet generation failed: {e}"))
        })?;
        let acc = StandAloneAccount::from_ed25519_seed(&wallet.seed)?;
        Ok((acc, wallet.seed.clone()))
    };
    let (steward_account, steward_seed) = gen_seed()?;
    let mut seat_accounts = Vec::with_capacity(regent_flags.len());
    let mut seat_addresses = Vec::with_capacity(regent_flags.len());
    let mut seat_seeds = Vec::with_capacity(regent_flags.len());
    let mut regent_accounts = Vec::with_capacity(regent_flags.len());
    let mut regent_addresses = Vec::with_capacity(regent_flags.len());
    let mut regent_seeds = Vec::with_capacity(regent_flags.len());

    for &has_regent in regent_flags {
        let (seat_acc, seat_seed) = gen_seed()?;
        seat_addresses.push(seat_acc.address().to_owned());
        seat_accounts.push(seat_acc);
        seat_seeds.push(seat_seed);
        if has_regent {
            let (reg_acc, reg_seed) = gen_seed()?;
            regent_addresses.push(Some(reg_acc.address().to_owned()));
            regent_accounts.push(Some(reg_acc));
            regent_seeds.push(Some(reg_seed));
        } else {
            regent_addresses.push(None);
            regent_accounts.push(None);
            regent_seeds.push(None);
        }
    }

    let disk = StewardKeyringDiskJson {
        format_version: STEWARD_KEYRING_FORMAT_VERSION,
        network_id,
        table_id,
        steward_address: steward_account.address().to_owned(),
        steward_seed,
        seat_addresses,
        seat_seeds,
        regent_addresses,
        regent_seeds,
    };
    let bytes = serde_json::to_vec_pretty(&disk)
        .map_err(|e| StewardError::Storage(format!("serialize keyring failed: {e}")))?;
    atomic_write_bytes(&safe, &bytes, true)?;
    Ok(StewardKeyRing {
        steward_account,
        seat_accounts,
        regent_accounts,
    })
}

const SHORT_SCHEDULE_MAX_TRANSIENT_POLL_ERRORS: u32 = 120;
const SHORT_SCHEDULE_MAX_POLL_BACKOFF_MS: u64 = 1_000;
const LIVE_CLUB_MAX_TRANSIENT_POLL_ERRORS: u32 = 80;
const LIVE_CLUB_MAX_POLL_BACKOFF_MS: u64 = 15_000;
const SEASON_MODE_MAX_TRANSIENT_POLL_ERRORS: u32 = 720;
const SEASON_MODE_MAX_POLL_BACKOFF_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TransientPollRetryPolicy {
    max_attempts: u32,
    max_delay_ms: u64,
}

impl TransientPollRetryPolicy {
    fn for_schedule(preset: TurnPacePreset, turn_period_secs: Option<u64>) -> Self {
        let effective_turn_secs = turn_period_secs.unwrap_or_else(|| u64::from(preset.turn_secs()));
        if effective_turn_secs < 120 {
            return Self {
                max_attempts: SHORT_SCHEDULE_MAX_TRANSIENT_POLL_ERRORS,
                max_delay_ms: SHORT_SCHEDULE_MAX_POLL_BACKOFF_MS,
            };
        }
        match preset {
            TurnPacePreset::SeasonMode if effective_turn_secs >= 3_600 => Self {
                max_attempts: SEASON_MODE_MAX_TRANSIENT_POLL_ERRORS,
                max_delay_ms: SEASON_MODE_MAX_POLL_BACKOFF_MS,
            },
            TurnPacePreset::SeasonMode | TurnPacePreset::LiveClub => Self {
                max_attempts: LIVE_CLUB_MAX_TRANSIENT_POLL_ERRORS,
                max_delay_ms: LIVE_CLUB_MAX_POLL_BACKOFF_MS,
            },
        }
    }

    const fn delay_ms_for_attempt(self, attempt: u32) -> u64 {
        let raw_shift = attempt.saturating_sub(1);
        let shift = if raw_shift > 16 { 16 } else { raw_shift };
        let raw = 25_u64.saturating_mul(1_u64 << shift);
        if raw > self.max_delay_ms {
            self.max_delay_ms
        } else {
            raw
        }
    }
}

fn format_reconcile_action_summary(action: &ReconcileAction) -> String {
    match action {
        ReconcileAction::ResubmitExistingBlob {
            last_ledger_seq,
            observed_validated_ledger,
            resubmitted,
            preliminary_result,
            ..
        } => format!(
            "ResubmitExistingBlob(last_ledger_seq={last_ledger_seq}, observed_validated_ledger={observed_validated_ledger}, resubmitted={resubmitted}, preliminary_result={})",
            preliminary_result.as_deref().unwrap_or("none")
        ),
        ReconcileAction::ReplaceOuterTicket {
            reverted_outer_hash,
            burned_outer_ticket,
            preserved_inner_tickets,
            preserved_inner_hashes,
        } => format!(
            "ReplaceOuterTicket(reverted_outer_hash={reverted_outer_hash}, burned_outer_ticket={}, preserved_inner_tickets={preserved_inner_tickets:?}, preserved_inner_hashes_count={})",
            burned_outer_ticket.map_or_else(|| "none".to_owned(), |t| t.to_string()),
            preserved_inner_hashes.len()
        ),
        ReconcileAction::ResignSameTickets {
            next_lls,
            outer_ticket,
            inner_tickets,
            inner_hashes,
            observed_validated_ledger,
        } => format!(
            "ResignSameTickets(next_lls={next_lls}, observed_validated_ledger={observed_validated_ledger}, outer_ticket={}, inner_tickets={inner_tickets:?}, inner_hashes_count={})",
            outer_ticket.map_or_else(|| "none".to_owned(), |t| t.to_string()),
            inner_hashes.len()
        ),
    }
}

fn format_drand_probe_failures(probes: &[DrandRelayProbe]) -> String {
    probes
        .iter()
        .map(|p| {
            let status_txt = p
                .status
                .map_or_else(|| "none".to_owned(), |s| s.to_string());
            let err_txt = p.error.as_deref().unwrap_or("unknown");
            format!(
                "{} ({}): status={status_txt} error={err_txt}",
                p.base_url, p.api_version
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn extract_scrubbed_healthz_error(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let err = val.get("error").and_then(Value::as_str).map(str::trim);
        let detail = val.get("detail").and_then(Value::as_str).map(str::trim);
        match (err, detail) {
            (Some(e), Some(d)) if !e.is_empty() && !d.is_empty() => {
                return scrub_secret_text(&format!("{e} ({d})"));
            }
            (Some(e), _) if !e.is_empty() => return scrub_secret_text(e),
            (_, Some(d)) if !d.is_empty() => return scrub_secret_text(d),
            _ => {}
        }
    }
    let truncated: String = trimmed.chars().take(256).collect();
    scrub_secret_text(&truncated)
}

fn sleep_with_stop_check(
    total: Duration,
    stop_flag: Option<&AtomicBool>,
    stop_file: Option<&Path>,
) {
    let slice = Duration::from_millis(25);
    let mut remaining = total;
    while !remaining.is_zero() {
        if stop_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        if let Some(path) = stop_file
            && path.exists()
        {
            break;
        }
        let step = remaining.min(slice);
        std::thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
}

fn unsupported_json_format_version_error(
    label: &str,
    found: u32,
    supported: u32,
    restore_hint: &'static str,
    upgrade_hint: &'static str,
) -> StewardError {
    if found == 0 {
        StewardError::storage_with_hint(
            "corrupt JSON format_version 0",
            format!("{label} has format_version 0 (supported: 1..={supported})"),
            restore_hint,
        )
    } else {
        StewardError::storage_with_hint(
            "unsupported JSON format_version",
            format!("unsupported {label} format_version {found} (supported: 1..={supported})"),
            upgrade_hint,
        )
    }
}

fn load_steward_keyring(
    path: &Path,
    data_dir: &Path,
    expected_network_id: u32,
) -> Result<StewardKeyRing, StewardError> {
    let safe = validate_secret_file_path("--keyring-file", path, Some(data_dir), &[])?;
    let bytes = fs::read(&safe).map_err(|e| {
        StewardError::storage_with_hint(
            "unable to read steward keyring file",
            format!("{} ({e})", safe.display()),
            "verify --keyring-file / STEWARD_KEYRING_FILE path and file permissions (0600); a new table creates this file automatically on first 'league-steward serve'",
        )
    })?;
    let parsed: StewardKeyringDiskJson = serde_json::from_slice(&bytes).map_err(|e| {
        StewardError::storage_with_hint(
            "corrupt steward keyring JSON",
            format!("{} ({e})", safe.display()),
            "verify --keyring-file / STEWARD_KEYRING_FILE points to a valid keyring JSON or restore it from your 0700 secrets backup",
        )
    })?;
    if parsed.format_version == 0 || parsed.format_version > STEWARD_KEYRING_FORMAT_VERSION {
        return Err(unsupported_json_format_version_error(
            "keyring",
            parsed.format_version,
            STEWARD_KEYRING_FORMAT_VERSION,
            "inspect or restore --keyring-file from a valid backup (format_version 0 indicates a corrupt or uninitialized keyring header)",
            "upgrade league-steward to a release supporting this keyring format_version, or verify --keyring-file / STEWARD_KEYRING_FILE",
        ));
    }
    if parsed.network_id != expected_network_id {
        return Err(StewardError::Protocol(format!(
            "keyring network_id {} does not match active backend network_id {expected_network_id}",
            parsed.network_id
        )));
    }
    if parsed.seat_addresses.len() != parsed.seat_seeds.len()
        || parsed.regent_addresses.len() != parsed.regent_seeds.len()
        || parsed.seat_seeds.len() != parsed.regent_seeds.len()
    {
        return Err(StewardError::Storage(
            "keyring seat/regent array length mismatch".to_owned(),
        ));
    }

    let steward_account = StandAloneAccount::from_ed25519_seed(&parsed.steward_seed)?;
    if steward_account.address() != parsed.steward_address {
        return Err(StewardError::Storage(
            "keyring steward seed does not derive to recorded steward address".to_owned(),
        ));
    }
    let mut seat_accounts = Vec::with_capacity(parsed.seat_seeds.len());
    for (idx, (seed, addr)) in parsed
        .seat_seeds
        .iter()
        .zip(parsed.seat_addresses.iter())
        .enumerate()
    {
        let acc = StandAloneAccount::from_ed25519_seed(seed)?;
        if acc.address() != addr {
            return Err(StewardError::Storage(format!(
                "keyring seat {idx} seed does not derive to recorded address"
            )));
        }
        seat_accounts.push(acc);
    }
    let mut regent_accounts = Vec::with_capacity(parsed.regent_seeds.len());
    for (idx, (seed_opt, addr_opt)) in parsed
        .regent_seeds
        .iter()
        .zip(parsed.regent_addresses.iter())
        .enumerate()
    {
        match (seed_opt, addr_opt) {
            (Some(seed), Some(addr)) => {
                let acc = StandAloneAccount::from_ed25519_seed(seed)?;
                if acc.address() != addr {
                    return Err(StewardError::Storage(format!(
                        "keyring regent {idx} seed does not derive to recorded address"
                    )));
                }
                regent_accounts.push(Some(acc));
            }
            (None, None) => regent_accounts.push(None),
            _ => {
                return Err(StewardError::Storage(format!(
                    "keyring regent {idx} address/seed presence mismatch"
                )));
            }
        }
    }
    Ok(StewardKeyRing {
        steward_account,
        seat_accounts,
        regent_accounts,
    })
}

fn emit_json_line(out: &mut dyn Write, value: &Value) {
    let raw = value.to_string();
    let scrubbed = scrub_secret_text(&raw);
    let _ = writeln!(out, "{scrubbed}");
    let _ = out.flush();
}

#[derive(Clone)]
struct DaemonStaticMeta {
    table_id: u64,
    network_id: u32,
    preset: TurnPacePreset,
    clock_scale: u32,
    layout_seed: u64,
    seat_count: u8,
    human_seats: Vec<u8>,
    steward_address: String,
    seat_addresses: Vec<String>,
}

impl DaemonStaticMeta {
    fn from_steward<C: StewardLedgerClient>(
        steward: &GameTableSteward<'_, C>,
        cfg: &ServeConfig,
        network_id: u32,
    ) -> Self {
        let seat_addresses: Vec<String> = (0..steward.seat_count())
            .filter_map(|s| steward.seat_account(s).map(|a| a.address().to_owned()))
            .collect();
        Self {
            table_id: steward.table_id().0,
            network_id,
            preset: cfg.preset,
            clock_scale: cfg.clock_scale,
            layout_seed: cfg.layout_seed,
            seat_count: steward.seat_count(),
            human_seats: cfg.human_seats.clone(),
            steward_address: steward.steward_account().address().to_owned(),
            seat_addresses,
        }
    }
}

fn persist_daemon_state_parts(
    data_dir: &Path,
    archivist: &ArchivistMirror,
    reserve_pool: &StewardReservePool,
    static_meta: &DaemonStaticMeta,
    boot_ledger_index: u64,
    last_observed_ledger: u64,
    last_genesis_hash: Option<String>,
) -> Result<(), StewardError> {
    let archivist_bytes = archivist.to_json_bytes()?;
    atomic_write_public_json_bytes(&data_dir.join(ARCHIVIST_FILENAME), &archivist_bytes)?;

    let reserve_bytes = serde_json::to_vec_pretty(reserve_pool)
        .map_err(|e| StewardError::Storage(format!("serialize reserve pool failed: {e}")))?;
    atomic_write_public_json_bytes(&data_dir.join(RESERVE_POOL_FILENAME), &reserve_bytes)?;

    let meta = DaemonMetaJson {
        format_version: DAEMON_META_FORMAT_VERSION,
        table_id: static_meta.table_id,
        network_id: static_meta.network_id,
        preset: static_meta.preset,
        clock_scale: static_meta.clock_scale,
        layout_seed: static_meta.layout_seed,
        seat_count: static_meta.seat_count,
        human_seats: static_meta.human_seats.clone(),
        steward_address: static_meta.steward_address.clone(),
        seat_addresses: static_meta.seat_addresses.clone(),
        boot_ledger_index,
        last_observed_ledger,
        last_genesis_hash,
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta)
        .map_err(|e| StewardError::Storage(format!("serialize meta.json failed: {e}")))?;
    atomic_write_public_json_bytes(&data_dir.join(META_FILENAME), &meta_bytes)?;
    Ok(())
}

fn attach_daemon_state_persister<C: StewardLedgerClient, B>(
    coord: &mut StewardTableCoordinator<'_, C, B>,
    data_dir: PathBuf,
    cfg: &ServeConfig,
    boot_ledger_index: u64,
    last_genesis_hash: Option<String>,
) where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    let network_id = cfg.backend.expected_network_id();
    let static_meta = DaemonStaticMeta::from_steward(coord.steward(), cfg, network_id);
    coord.set_state_persister(move |archivist, reserve_pool, observed_ledger| {
        persist_daemon_state_parts(
            &data_dir,
            archivist,
            reserve_pool,
            &static_meta,
            boot_ledger_index,
            observed_ledger,
            last_genesis_hash.clone(),
        )
    });
}

fn persist_daemon_state<C: StewardLedgerClient>(
    data_dir: &Path,
    steward: &GameTableSteward<'_, C>,
    cfg: &ServeConfig,
    boot_ledger_index: u64,
    last_genesis_hash: Option<String>,
) -> Result<(), StewardError> {
    let network_id = cfg.backend.expected_network_id();
    let static_meta = DaemonStaticMeta::from_steward(steward, cfg, network_id);
    let last_observed_ledger =
        u64::from(steward.ledger_proof_view(network_id).validated_ledger_index);
    persist_daemon_state_parts(
        data_dir,
        steward.archivist(),
        steward.reserve_pool(),
        &static_meta,
        boot_ledger_index,
        last_observed_ledger,
        last_genesis_hash,
    )
}

fn parse_daemon_meta_slice(bytes: &[u8], label: &str) -> Result<DaemonMetaJson, StewardError> {
    let meta: DaemonMetaJson = serde_json::from_slice(bytes).map_err(|e| {
        StewardError::storage_with_hint(
            "corrupt steward metadata JSON",
            format!("{label} ({e})"),
            "inspect or restore meta.json in --data-dir from backup, or verify --data-dir",
        )
    })?;
    if meta.format_version == 0 || meta.format_version > DAEMON_META_FORMAT_VERSION {
        return Err(unsupported_json_format_version_error(
            label,
            meta.format_version,
            DAEMON_META_FORMAT_VERSION,
            "inspect or restore meta.json in --data-dir from backup, or verify --data-dir (format_version 0 indicates a corrupt metadata header)",
            "upgrade league-steward to a release supporting this meta.json format_version, or verify --data-dir",
        ));
    }
    Ok(meta)
}

struct ResumedDaemonState {
    store: StewardStore,
    keyring: StewardKeyRing,
    archivist_bytes: Vec<u8>,
    archivist: ArchivistMirror,
    reserve_pool: StewardReservePool,
    meta_opt: Option<DaemonMetaJson>,
    clock_before: TableClockStateRow,
    effective_boot_ledger: u64,
    prev_ledger: u64,
    effective_genesis: Option<String>,
    expected_post_sweep_balances: Option<AccountLinesBalanceSnapshot>,
    season_closes_after_turn: bool,
    recovered_from_snapshot: bool,
}

fn load_resumable_daemon_state(
    data_dir: &Path,
    keyring_file: &Path,
    network_id: u32,
) -> Result<ResumedDaemonState, StewardError> {
    let db_path = data_dir.join(SQLITE_FILENAME);
    let archivist_path = data_dir.join(ARCHIVIST_FILENAME);
    let reserve_path = data_dir.join(RESERVE_POOL_FILENAME);
    let meta_path = data_dir.join(META_FILENAME);

    let store = StewardStore::open(&db_path)?;
    let pragmas = store.pragma_status()?;
    let schema_ver = store.schema_version()?;
    if !pragmas.journal_mode.eq_ignore_ascii_case("wal")
        || pragmas.synchronous != 2
        || pragmas.foreign_keys != 1
        || schema_ver != STEWARD_STORE_SCHEMA_VERSION
    {
        return Err(StewardError::Storage(format!(
            "SQLite WAL verification failed: mode={} sync={} fk={} schema={schema_ver}",
            pragmas.journal_mode, pragmas.synchronous, pragmas.foreign_keys
        )));
    }

    let keyring = load_steward_keyring(keyring_file, data_dir, network_id)?;
    let disk_archivist_bytes = fs::read(&archivist_path).map_err(|e| {
        StewardError::Storage(format!("read {} failed: {e}", archivist_path.display()))
    })?;
    let disk_archivist = ArchivistMirror::from_json_slice(&disk_archivist_bytes)?;
    let mut archivist = disk_archivist.clone();
    let mut archivist_bytes = disk_archivist_bytes;
    let mut snapshot_reserve_pool: Option<StewardReservePool> = None;
    let mut recovered_from_snapshot = false;

    if let Some(pinned) = store.load_pinned_ledger_record(
        PinnedLedgerRecordKind::ArchivistSnapshot,
        ARCHIVIST_SNAPSHOT_KEY,
    )? {
        let snapshot: ArchivistStoreSnapshot =
            serde_json::from_str(&pinned.payload_json).map_err(|e| {
                StewardError::Storage(format!("parse SQLite ArchivistSnapshot record failed: {e}"))
            })?;
        snapshot.archivist.verify_hash_chain()?;
        let disk_len = disk_archivist.events().len();
        if snapshot.archivist.events().len() > disk_len {
            if snapshot.archivist.events()[..disk_len] != *disk_archivist.events() {
                return Err(StewardError::ArchivistIntegrity(
                    "SQLite ArchivistSnapshot diverges from on-disk archivist.json prefix"
                        .to_owned(),
                ));
            }
            archivist_bytes = snapshot.archivist.to_json_bytes()?;
            archivist = snapshot.archivist;
            snapshot_reserve_pool = Some(snapshot.reserve_pool);
            recovered_from_snapshot = true;
        }
    }

    let reserve_pool: StewardReservePool = if let Some(pool) = snapshot_reserve_pool {
        pool
    } else if reserve_path.exists() {
        let raw = fs::read(&reserve_path).map_err(|e| {
            StewardError::Storage(format!("read {} failed: {e}", reserve_path.display()))
        })?;
        serde_json::from_slice(&raw).map_err(|e| {
            StewardError::Storage(format!("parse {} failed: {e}", reserve_path.display()))
        })?
    } else {
        StewardReservePool::new(
            ReserveParams::default(),
            DEFAULT_TESTNET_FAUCET_GRANT_DROPS * 2,
        )
    };

    let meta_opt: Option<DaemonMetaJson> = if meta_path.exists() {
        let raw = fs::read(&meta_path).map_err(|e| {
            StewardError::Storage(format!("read {} failed: {e}", meta_path.display()))
        })?;
        let label = meta_path.display().to_string();
        Some(parse_daemon_meta_slice(&raw, &label)?)
    } else {
        None
    };

    let clock_before = store.load_table_clock_state()?.ok_or_else(|| {
        StewardError::Storage(
            "cannot resume steward: missing table_clock_state row in SQLite WAL".to_owned(),
        )
    })?;
    let effective_boot_ledger = meta_opt
        .as_ref()
        .map_or(clock_before.open_ledger_index, |m| m.boot_ledger_index);
    let prev_ledger = meta_opt
        .as_ref()
        .map_or(clock_before.last_validated_ledger_index, |m| {
            m.last_observed_ledger
                .max(clock_before.last_validated_ledger_index)
        });
    let effective_genesis = meta_opt.as_ref().and_then(|m| m.last_genesis_hash.clone());
    let (expected_post_sweep_balances, season_closes_after_turn) =
        if clock_before.phase == TableClockPhase::Settling {
            match expected_account_lines_snapshot_from_archivist(&archivist, clock_before.turn)? {
                Some((snapshot, season_closes)) => (Some(snapshot), season_closes),
                None => (None, false),
            }
        } else {
            (None, false)
        };

    Ok(ResumedDaemonState {
        store,
        keyring,
        archivist_bytes,
        archivist,
        reserve_pool,
        meta_opt,
        clock_before,
        effective_boot_ledger,
        prev_ledger,
        effective_genesis,
        expected_post_sweep_balances,
        season_closes_after_turn,
        recovered_from_snapshot,
    })
}

fn infer_turn_pace_preset(clock: &TableClockStateRow) -> TurnPacePreset {
    let span = clock
        .t_commit_close_unix
        .saturating_sub(clock.open_close_time_unix);
    if span <= u64::from(TurnPacePreset::LiveClub.turn_secs()) {
        TurnPacePreset::LiveClub
    } else {
        TurnPacePreset::SeasonMode
    }
}

fn summarize_reconcile_action(action: &ReconcileAction) -> DaemonReconcileActionSummary {
    match action {
        ReconcileAction::ResubmitExistingBlob {
            signed_blob,
            last_ledger_seq,
            observed_validated_ledger,
            resubmitted,
            preliminary_result,
        } => DaemonReconcileActionSummary::ResubmitExistingBlob {
            signed_blob_bytes: signed_blob.len() / 2,
            last_ledger_seq: *last_ledger_seq,
            observed_validated_ledger: *observed_validated_ledger,
            resubmitted: *resubmitted,
            preliminary_result: preliminary_result.as_deref().map(scrub_secret_text),
        },
        ReconcileAction::ReplaceOuterTicket {
            reverted_outer_hash,
            burned_outer_ticket,
            preserved_inner_tickets,
            preserved_inner_hashes,
        } => DaemonReconcileActionSummary::ReplaceOuterTicket {
            reverted_outer_hash: reverted_outer_hash.clone(),
            burned_outer_ticket: *burned_outer_ticket,
            preserved_inner_tickets: preserved_inner_tickets.clone(),
            preserved_inner_hashes: preserved_inner_hashes.clone(),
        },
        ReconcileAction::ResignSameTickets {
            next_lls,
            outer_ticket,
            inner_tickets,
            inner_hashes,
            observed_validated_ledger,
        } => DaemonReconcileActionSummary::ResignSameTickets {
            next_lls: *next_lls,
            outer_ticket: *outer_ticket,
            inner_tickets: inner_tickets.clone(),
            inner_hashes: inner_hashes.clone(),
            observed_validated_ledger: *observed_validated_ledger,
        },
    }
}

fn reconcile_needs_action_hint(action: &ReconcileAction) -> String {
    match action {
        ReconcileAction::ResubmitExistingBlob { resubmitted: false, .. } => {
            "in-flight blob has not expired; run 'league-steward reconcile --data-dir <path> --apply' to idempotently resubmit the existing signed blob and check Step-5 completion".to_owned()
        }
        ReconcileAction::ResubmitExistingBlob { resubmitted: true, .. } => {
            "existing signed blob was resubmitted; wait for ledger validation then re-run 'league-steward reconcile --data-dir <path> --apply' for Step 5 or resume 'league-steward serve'".to_owned()
        }
        ReconcileAction::ReplaceOuterTicket { .. } => {
            "cannot be auto-resolved by 'reconcile --apply': outer BatchV1_1 reverted inner legs; inspect SQLite WAL backups and manually replace only the outer TicketSequence preserving inner tickets/hashes before resuming".to_owned()
        }
        ReconcileAction::ResignSameTickets { next_lls, .. } => {
            format!("cannot be auto-resolved by 'reconcile --apply': tx expired unvalidated (tefMAX_LEDGER); inspect SQLite WAL backups and manually re-sign with the preserved tickets and recommended next_lls={next_lls} before resuming")
        }
    }
}

/// Runs the 5-step SQLite WAL and XRPL ledger crash reconciler (`league-steward reconcile`)
/// over any [`XrplRpcClient`].
///
/// By default (`cfg.apply == false`), sets `auto_resubmit_in_flight = false` and emits a
/// secret-free [`DaemonReconcileReport`] without submitting new XRPL transactions. When
/// `cfg.apply == true`, executes idempotent `ResubmitExistingBlob` submission and Step-5
/// turn completion.
pub fn run_reconcile_with_client(
    client: &dyn XrplRpcClient,
    cfg: &ReconcileConfig,
) -> Result<DaemonReconcileReport, StewardError> {
    let network_id = cfg.backend.expected_network_id();
    if client.network_id() != network_id {
        return Err(StewardError::Protocol(format!(
            "connected XRPL client reports network_id {}, expected {network_id}",
            client.network_id()
        )));
    }
    let _ = validate_secret_file_path(
        "--keyring-file",
        &cfg.keyring_file,
        Some(&cfg.data_dir),
        &[],
    )?;

    let db_path = cfg.data_dir.join(SQLITE_FILENAME);
    let archivist_path = cfg.data_dir.join(ARCHIVIST_FILENAME);
    let has_db = db_path.exists();
    let has_archivist = archivist_path.exists();
    let has_keyring = cfg.keyring_file.exists();
    if !(has_db && has_archivist && has_keyring) {
        if has_db || has_archivist {
            return Err(StewardError::storage_with_hint(
                "incomplete persisted steward state; cannot reconcile",
                format!(
                    "data_dir={} steward.sqlite3={has_db} archivist.json={has_archivist} keyring_file={} keyring_exists={has_keyring}",
                    cfg.data_dir.display(),
                    cfg.keyring_file.display()
                ),
                "verify --data-dir and --keyring-file paths match the existing table before running reconcile",
            ));
        }
        return Err(StewardError::storage_with_hint(
            "steward state directory is not initialized; cannot reconcile",
            cfg.data_dir.display().to_string(),
            "check --data-dir / STEWARD_DATA_DIR or initialize a new table with 'league-steward serve'",
        ));
    }

    let state = load_resumable_daemon_state(&cfg.data_dir, &cfg.keyring_file, network_id)?;
    let preset = state
        .meta_opt
        .as_ref()
        .map_or_else(|| infer_turn_pace_preset(&state.clock_before), |m| m.preset);
    let outcome = reconcile_on_startup(
        client,
        &state.store,
        &ReconcileRequest {
            steward_address: state.keyring.steward_account.address().to_owned(),
            expected_network_id: network_id,
            previous_genesis_hash: state.effective_genesis.clone(),
            preset,
            expected_post_sweep_balances: state.expected_post_sweep_balances.clone(),
            auto_resubmit_in_flight: cfg.apply,
            season_closes_after_turn: state.season_closes_after_turn,
        },
    )?;

    if cfg.apply
        && state.recovered_from_snapshot
        && matches!(
            outcome,
            ReconcileOutcome::IdleReady { .. } | ReconcileOutcome::TurnCompleted { .. }
        )
        && let Some(ref meta) = state.meta_opt
    {
        let static_meta = DaemonStaticMeta {
            table_id: meta.table_id,
            network_id: meta.network_id,
            preset: meta.preset,
            clock_scale: meta.clock_scale,
            layout_seed: meta.layout_seed,
            seat_count: meta.seat_count,
            human_seats: meta.human_seats.clone(),
            steward_address: meta.steward_address.clone(),
            seat_addresses: meta.seat_addresses.clone(),
        };
        persist_daemon_state_parts(
            &cfg.data_dir,
            &state.archivist,
            &state.reserve_pool,
            &static_meta,
            state.effective_boot_ledger,
            state.prev_ledger,
            state.effective_genesis.clone(),
        )?;
    }

    let result = match outcome {
        ReconcileOutcome::NeedsPhoenixRehydration { wipe_signal } => {
            DaemonReconcileOutcomeSummary::NeedsPhoenixRehydration {
                wipe_code: wipe_signal.code().to_owned(),
                detail: scrub_secret_text(&wipe_signal.to_string()),
                hint: "run 'league-steward serve --data-dir <path>' to execute automatic 3-wave Phoenix state rehydration against the wiped or rewound ledger".to_owned(),
            }
        }
        ReconcileOutcome::IdleReady {
            turn,
            phase,
            observed_validated_ledger,
        } => DaemonReconcileOutcomeSummary::IdleReady {
            turn,
            phase: phase.as_str().to_owned(),
            observed_validated_ledger,
            hint: "table state is consistent and idle; safe to start or resume 'league-steward serve --data-dir <path>'".to_owned(),
        },
        ReconcileOutcome::NeedsAction {
            turn,
            step_idx,
            tx_kind,
            action,
        } => {
            let matching_row = state
                .store
                .list_tx_intents_for_turn(turn)?
                .into_iter()
                .find(|row| row.step_idx == step_idx);
            let (tx_intent, tickets, candidate_outer_hashes) = match matching_row {
                Some(row) => (
                    Some(DaemonTxIntentSummary {
                        step_idx: row.step_idx,
                        tx_kind: row.tx_kind,
                        status: row.status.as_str().to_owned(),
                        last_ledger_seq: row.last_ledger_seq,
                        precomputed_outer_hash: row.precomputed_outer_hash,
                    }),
                    Some(row.tickets),
                    row.candidate_outer_hashes,
                ),
                None => (None, None, Vec::new()),
            };
            let hint = reconcile_needs_action_hint(&action);
            DaemonReconcileOutcomeSummary::NeedsAction {
                turn,
                step_idx,
                tx_kind,
                tx_intent,
                tickets,
                candidate_outer_hashes,
                action: summarize_reconcile_action(&action),
                hint,
            }
        }
        ReconcileOutcome::StepRejectedPermanent {
            turn,
            step_idx,
            tx_kind,
            outer_hash,
            engine_result,
        } => DaemonReconcileOutcomeSummary::StepRejectedPermanent {
            turn,
            step_idx,
            tx_kind,
            outer_hash,
            engine_result: scrub_secret_text(&engine_result),
            hint: "cannot be auto-resolved by 'reconcile --apply': step validated with a non-tesSUCCESS result; inspect the pinned ledger receipt, tx_intents, and SQLite WAL backups for manual remediation".to_owned(),
        },
        ReconcileOutcome::TurnCompleted {
            completed_turn,
            next_turn,
            settled_ledger_index,
            wal_checkpoint,
        } => DaemonReconcileOutcomeSummary::TurnCompleted {
            completed_turn,
            next_turn,
            settled_ledger_index,
            wal_checkpoint,
            hint: "Step-5 account_lines parity passed and SQLite WAL checkpointed; safe to resume 'league-steward serve --data-dir <path>'".to_owned(),
        },
    };

    Ok(DaemonReconcileReport {
        table_id: state.clock_before.table_id.0,
        network_id,
        apply: cfg.apply,
        result,
    })
}

/// Runs the `serve` startup, crash-recovery / 3-wave Phoenix rehydration, loopback HTTP server,
/// atomic Archivist persistence, and graceful WAL checkpoint loop over any [`StewardLedgerClient`].
pub fn run_serve_with_client<C, B>(
    client: &C,
    cfg: &ServeConfig,
    beacon_provider: B,
    stop_flag: Option<&AtomicBool>,
    stdout: &mut dyn Write,
) -> Result<ServeSummary, StewardError>
where
    C: StewardLedgerClient,
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    run_serve_with_client_and_policy(client, cfg, beacon_provider, stop_flag, stdout, None)
}

fn run_serve_with_client_and_policy<C, B>(
    client: &C,
    cfg: &ServeConfig,
    beacon_provider: B,
    stop_flag: Option<&AtomicBool>,
    stdout: &mut dyn Write,
    retry_policy_override: Option<TransientPollRetryPolicy>,
) -> Result<ServeSummary, StewardError>
where
    C: StewardLedgerClient,
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    let network_id = cfg.backend.expected_network_id();
    if client.network_id() != network_id {
        return Err(StewardError::Protocol(format!(
            "connected XRPL client reports network_id {}, expected {network_id}",
            client.network_id()
        )));
    }
    let _ = validate_secret_file_path(
        "--keyring-file",
        &cfg.keyring_file,
        Some(&cfg.data_dir),
        &[],
    )?;
    let _ = validate_secret_file_path(
        "--treasury-file",
        &cfg.treasury_file,
        Some(&cfg.data_dir),
        &[],
    )?;

    let db_path = cfg.data_dir.join(SQLITE_FILENAME);
    let archivist_path = cfg.data_dir.join(ARCHIVIST_FILENAME);

    let has_db = db_path.exists();
    let has_archivist = archivist_path.exists();
    let has_keyring = cfg.keyring_file.exists();

    let table_cfg = StewardTableConfig {
        network_id,
        preset: cfg.preset,
        clock_scale: cfg.clock_scale,
        commodities: None,
    };

    let (coord, resumed, phoenix_rehydrated, boot_ledger_index, last_genesis_hash) = if has_db
        && has_archivist
        && has_keyring
    {
        let state = load_resumable_daemon_state(&cfg.data_dir, &cfg.keyring_file, network_id)?;
        let mut effective_boot_ledger = state.effective_boot_ledger;
        let mut effective_genesis = state.effective_genesis;
        let steward_addr = state.keyring.steward_account.address().to_owned();

        let reconcile_outcome = reconcile_on_startup(
            client,
            &state.store,
            &ReconcileRequest {
                steward_address: steward_addr,
                expected_network_id: network_id,
                previous_genesis_hash: effective_genesis.clone(),
                preset: cfg.preset,
                expected_post_sweep_balances: state.expected_post_sweep_balances,
                auto_resubmit_in_flight: false,
                season_closes_after_turn: state.season_closes_after_turn,
            },
        )?;

        let mut steward = GameTableSteward::from_archivist_bytes(
            client,
            &state.archivist_bytes,
            state.keyring,
            state.reserve_pool,
            state.prev_ledger,
        )?;

        let mut did_phoenix = false;
        match reconcile_outcome {
            ReconcileOutcome::NeedsPhoenixRehydration { wipe_signal } => {
                let report = steward.rehydrate_if_wiped()?.ok_or_else(|| {
                    StewardError::PhoenixRehydrationFailed(format!(
                        "reconciler detected {} but steward.rehydrate_if_wiped returned None",
                        wipe_signal.code()
                    ))
                })?;
                did_phoenix = true;
                effective_boot_ledger = report.phoenix.rehydrated_ledger;
                effective_genesis = None;
                persist_daemon_state(&cfg.data_dir, &steward, cfg, effective_boot_ledger, None)?;
                // Update the ledger watermark in SQLite while preserving turn deadlines verbatim!
                let mut updated_clock = state.clock_before;
                updated_clock.last_validated_ledger_index = report.phoenix.rehydrated_ledger;
                updated_clock.last_validated_ledger_hash.clear();
                state.store.save_table_clock_state(&updated_clock)?;
                emit_json_line(
                    stdout,
                    &json!({
                        "event": "phoenix_rehydrated",
                        "table_id": steward.table_id().0,
                        "network_id": network_id,
                        "turn": report.turn,
                        "wipe_code": report.wipe_code,
                        "previous_ledger": report.phoenix.previous_ledger,
                        "rehydrated_ledger": report.phoenix.rehydrated_ledger,
                        "batches_verified": report.phoenix.total_batches_verified,
                    }),
                );
            }
            ReconcileOutcome::IdleReady { .. } | ReconcileOutcome::TurnCompleted { .. } => {
                if state.recovered_from_snapshot {
                    persist_daemon_state(
                        &cfg.data_dir,
                        &steward,
                        cfg,
                        effective_boot_ledger,
                        effective_genesis.clone(),
                    )?;
                }
            }
            ReconcileOutcome::NeedsAction {
                turn,
                step_idx,
                tx_kind,
                action,
            } => {
                let action_desc = format_reconcile_action_summary(&action);
                let (summary, hint) = match &action {
                    ReconcileAction::ResubmitExistingBlob { .. } => (
                        "interrupted mid-settlement step has an in-flight blob requiring reconciliation",
                        "run 'league-steward reconcile --data-dir <path>' and 'league-steward status --data-dir <path>', then run 'league-steward reconcile --data-dir <path> --apply' to resubmit the in-flight blob before restarting serve",
                    ),
                    ReconcileAction::ReplaceOuterTicket { .. } => (
                        "reverted outer BatchV1_1 settlement step requires manual ticket replacement",
                        "run 'league-steward reconcile --data-dir <path>' and 'league-steward status --data-dir <path>', inspect SQLite WAL backups, and manually replace only the outer TicketSequence preserving inner tickets/hashes ('reconcile --apply' cannot auto-resolve ReplaceOuterTicket)",
                    ),
                    ReconcileAction::ResignSameTickets { .. } => (
                        "expired settlement step requires manual re-signing with preserved tickets",
                        "run 'league-steward reconcile --data-dir <path>' and 'league-steward status --data-dir <path>', inspect SQLite WAL backups, and manually re-sign with the preserved tickets and recommended next_lls ('reconcile --apply' cannot auto-resolve ResignSameTickets)",
                    ),
                };
                return Err(StewardError::reconciliation_halt_with_hint(
                    summary,
                    format!(
                        "turn={turn} step_idx={step_idx} tx_kind={tx_kind} action={action_desc}; inspect with `league-steward reconcile --data-dir {}` or `league-steward status --data-dir {}`",
                        cfg.data_dir.display(),
                        cfg.data_dir.display()
                    ),
                    hint,
                ));
            }
            ReconcileOutcome::StepRejectedPermanent {
                turn,
                step_idx,
                tx_kind,
                outer_hash,
                engine_result,
            } => {
                return Err(StewardError::reconciliation_halt_with_hint(
                    "permanently rejected settlement step blocks resume",
                    format!(
                        "turn={turn} step_idx={step_idx} tx_kind={tx_kind} outer_hash={outer_hash} result={engine_result}; inspect with `league-steward reconcile --data-dir {}` or `league-steward status --data-dir {}`",
                        cfg.data_dir.display(),
                        cfg.data_dir.display()
                    ),
                    "run 'league-steward reconcile --data-dir <path>' and 'league-steward status --data-dir <path>', inspect the pinned ledger receipt and SQLite WAL backups for manual review ('reconcile --apply' cannot resolve StepRejectedPermanent)",
                ));
            }
        }

        let mut coord = StewardTableCoordinator::restore_from_store(
            steward,
            table_cfg,
            beacon_provider,
            state.store,
        )?;
        attach_daemon_state_persister(
            &mut coord,
            cfg.data_dir.clone(),
            cfg,
            effective_boot_ledger,
            effective_genesis.clone(),
        );
        (
            coord,
            true,
            did_phoenix,
            effective_boot_ledger,
            effective_genesis,
        )
    } else if has_db || has_archivist {
        return Err(StewardError::storage_with_hint(
            "incomplete persisted steward state; refusing to overwrite existing data",
            format!(
                "data_dir={} steward.sqlite3={} archivist.json={} keyring_file={} keyring_exists={}",
                cfg.data_dir.display(),
                has_db,
                has_archivist,
                cfg.keyring_file.display(),
                has_keyring
            ),
            "verify --data-dir and --keyring-file paths match the existing table, or restore missing files before restarting serve",
        ));
    } else {
        fs::create_dir_all(&cfg.data_dir).map_err(|e| {
            StewardError::Storage(format!(
                "create data-dir {} failed: {e}",
                cfg.data_dir.display()
            ))
        })?;
        let (boot_ledger, open_ripple_close) = client.validated_close_time()?;
        let turn_period_secs = u64::from(cfg.preset.turn_secs()).max(6);
        let turn_1_close_unix = open_ripple_close
            .saturating_add(XRPL_RIPPLE_EPOCH_UNIX)
            .saturating_add(turn_period_secs)
            .max(DRAND_QUICKNET_GENESIS_UNIX + 60);
        let schedule = DrandSchedule {
            turn_1_close_unix,
            turn_period_secs,
        };
        let (mut spec, deal) = TableSpec::standard_game_chiral_ring_with_mandates(
            TableId(cfg.table_id),
            cfg.seats,
            cfg.layout_seed,
            schedule,
        )?;
        for (idx, seat_cfg) in spec.seats.iter_mut().enumerate() {
            seat_cfg.identity = if cfg.human_seats.contains(&(idx as u8)) {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
        }
        let regent_flags: Vec<bool> = spec.seats.iter().map(|s| s.regent.is_some()).collect();
        let keyring = if has_keyring {
            load_steward_keyring(&cfg.keyring_file, &cfg.data_dir, network_id)?
        } else {
            generate_and_save_steward_keyring(
                &cfg.keyring_file,
                &cfg.data_dir,
                network_id,
                cfg.table_id,
                &regent_flags,
            )?
        };

        let turn_span_ripple_secs =
            turn_period_secs.saturating_add(TURN_COMMIT_FINALITY_SLACK_SECS);
        let steward = GameTableSteward::bootstrap_with_ripple_turn_span_and_keyring(
            client,
            spec,
            cfg.layout_seed,
            deal,
            turn_span_ripple_secs,
            Some(keyring),
        )?;
        persist_daemon_state(&cfg.data_dir, &steward, cfg, boot_ledger, None)?;
        let store = StewardStore::open(&db_path)?;
        let mut coord =
            StewardTableCoordinator::with_store(steward, table_cfg, beacon_provider, store)?;
        attach_daemon_state_persister(&mut coord, cfg.data_dir.clone(), cfg, boot_ledger, None);
        (coord, false, false, boot_ledger, None)
    };

    let mut srv = StewardLoopbackServer::bind_loopback_ip(coord, cfg.bind_ip, cfg.port)?;
    let base_url = srv.base_url().to_owned();
    let health = srv.coordinator().health_status();
    emit_json_line(
        stdout,
        &json!({
            "event": "table_ready",
            "base_url": base_url,
            "table_id": health.table_id,
            "network_id": health.network_id,
            "turn": health.turn,
            "phase": health.phase,
            "seat_count": health.seat_count,
            "seats_joined": health.seats_joined,
            "resumed": resumed,
            "phoenix_rehydrated": phoenix_rehydrated,
        }),
    );

    let mut last_turn = srv.coordinator().steward().turn();
    let mut last_event_len = srv.coordinator().steward().archivist().len();
    let mut was_completed = srv.coordinator().completed().is_some();
    let turn_period_secs = srv
        .coordinator()
        .steward()
        .public_spec()
        .drand_schedule
        .map(|s| s.turn_period_secs);
    let poll_retry_policy = retry_policy_override
        .unwrap_or_else(|| TransientPollRetryPolicy::for_schedule(cfg.preset, turn_period_secs));

    loop {
        if stop_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        if let Some(ref stop_path) = cfg.stop_file
            && stop_path.exists()
        {
            break;
        }
        let prev_poll_errors = srv.coordinator().health_status().consecutive_poll_errors;
        let did_work = match srv.poll_once() {
            Ok(worked) => {
                for wal_warn in srv.coordinator_mut().take_wal_warnings() {
                    emit_json_line(stdout, &wal_warn);
                }
                if prev_poll_errors > 0 {
                    emit_json_line(
                        stdout,
                        &json!({
                            "event": "poll_error_recovered",
                            "table_id": srv.coordinator().steward().table_id().0,
                            "turn": srv.coordinator().steward().turn(),
                            "after_attempts": prev_poll_errors,
                        }),
                    );
                }
                worked
            }
            Err(err) if err.is_transient() => {
                for wal_warn in srv.coordinator_mut().take_wal_warnings() {
                    emit_json_line(stdout, &wal_warn);
                }
                let health_now = srv.coordinator().health_status();
                let consecutive_poll_errors = health_now.consecutive_poll_errors;
                let cur_event_len = srv.coordinator().steward().archivist().len();
                if cur_event_len != last_event_len {
                    persist_daemon_state(
                        &cfg.data_dir,
                        srv.coordinator().steward(),
                        cfg,
                        boot_ledger_index,
                        last_genesis_hash.clone(),
                    )?;
                    last_event_len = cur_event_len;
                }
                let err_msg = health_now
                    .last_poll_error
                    .unwrap_or_else(|| scrub_secret_text(&err.to_string()));
                let delay_ms = poll_retry_policy.delay_ms_for_attempt(consecutive_poll_errors);
                emit_json_line(
                    stdout,
                    &json!({
                        "event": "poll_error_retry",
                        "table_id": srv.coordinator().steward().table_id().0,
                        "turn": srv.coordinator().steward().turn(),
                        "attempt": consecutive_poll_errors,
                        "max_attempts": poll_retry_policy.max_attempts,
                        "retry_delay_ms": delay_ms,
                        "error": err_msg,
                    }),
                );
                if consecutive_poll_errors >= poll_retry_policy.max_attempts {
                    return Err(StewardError::exhausted_poll_retry(
                        &err,
                        consecutive_poll_errors,
                        poll_retry_policy.max_attempts,
                    ));
                }
                sleep_with_stop_check(
                    Duration::from_millis(delay_ms),
                    stop_flag,
                    cfg.stop_file.as_deref(),
                );
                continue;
            }
            Err(err) => {
                for wal_warn in srv.coordinator_mut().take_wal_warnings() {
                    emit_json_line(stdout, &wal_warn);
                }
                return Err(err);
            }
        };
        let cur_turn = srv.coordinator().steward().turn();
        let cur_event_len = srv.coordinator().steward().archivist().len();
        let is_completed = srv.coordinator().completed().is_some();

        if cur_turn != last_turn || cur_event_len != last_event_len || is_completed != was_completed
        {
            persist_daemon_state(
                &cfg.data_dir,
                srv.coordinator().steward(),
                cfg,
                boot_ledger_index,
                last_genesis_hash.clone(),
            )?;
            if cur_turn != last_turn {
                emit_json_line(
                    stdout,
                    &json!({
                        "event": "turn_settled",
                        "table_id": srv.coordinator().steward().table_id().0,
                        "settled_turn": last_turn,
                        "next_turn": cur_turn,
                        "phase": srv.coordinator().health_status().phase,
                    }),
                );
            }
            if is_completed && !was_completed {
                emit_json_line(
                    stdout,
                    &json!({
                        "event": "season_completed",
                        "table_id": srv.coordinator().steward().table_id().0,
                        "closed_turn": cur_turn,
                    }),
                );
            }
            last_turn = cur_turn;
            last_event_len = cur_event_len;
            was_completed = is_completed;
        }

        if let Some(max_t) = cfg.max_turns
            && (cur_turn > max_t || is_completed)
        {
            break;
        }

        if !did_work {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    for wal_warn in srv.coordinator_mut().take_wal_warnings() {
        emit_json_line(stdout, &wal_warn);
    }
    persist_daemon_state(
        &cfg.data_dir,
        srv.coordinator().steward(),
        cfg,
        boot_ledger_index,
        last_genesis_hash,
    )?;
    if let Some(store) = srv.coordinator().store()
        && let Err(err) = store.checkpoint_truncate()
    {
        if is_wal_checkpoint_busy_error(&err) {
            let err_msg = scrub_secret_text(&err.to_string());
            emit_json_line(
                stdout,
                &json!({
                    "event": "wal_checkpoint_deferred",
                    "table_id": srv.coordinator().steward().table_id().0,
                    "turn": srv.coordinator().steward().turn(),
                    "stage": "shutdown",
                    "error": err_msg,
                }),
            );
        } else {
            return Err(err);
        }
    }

    let final_health = srv.coordinator().health_status();
    emit_json_line(
        stdout,
        &json!({
            "event": "shutdown",
            "table_id": final_health.table_id,
            "turn": final_health.turn,
            "phase": final_health.phase,
            "completed": final_health.completed,
            "seats_joined": final_health.seats_joined,
        }),
    );

    Ok(ServeSummary {
        base_url,
        resumed,
        phoenix_rehydrated,
        table_id: final_health.table_id,
        network_id: final_health.network_id,
        final_turn: final_health.turn,
        completed: final_health.completed,
        seats_joined: final_health.seats_joined,
    })
}

/// Runs `preflight` verification over injected XRPL Testnet, `drand quicknet`, and faucet transports.
pub fn run_preflight_with_clients<T, D, F>(
    testnet: &Testnet<T>,
    drand_relays: &[DrandRelayEndpoint],
    drand_transport: &D,
    faucet: &F,
    cfg: &PreflightConfig,
    extra_forbidden: &[&Path],
) -> Result<PreflightReport, StewardError>
where
    T: Transport,
    D: DrandHttpTransport,
    F: FaucetTransport,
{
    let status = testnet.validated_ledger_status()?;
    let amendments = testnet.verify_required_amendments()?;
    if amendments.verified_enabled.len() < TESTNET_REQUIRED_AMENDMENTS.len() {
        return Err(StewardError::Protocol(format!(
            "only {} of {} required XRPL Testnet amendments are enabled",
            amendments.verified_enabled.len(),
            TESTNET_REQUIRED_AMENDMENTS.len()
        )));
    }

    let probe_timeout = Duration::from_millis(DRAND_DEFAULT_TIMEOUT_MS);
    let mut relay_probes = Vec::with_capacity(drand_relays.len());
    let mut relays_ok = 0_usize;
    for relay in drand_relays {
        let info_url = relay.quicknet_info_url();
        match drand_transport.get(&info_url, probe_timeout) {
            Ok(resp) if resp.status == 200 => {
                let hash_matches = serde_json::from_str::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| {
                        v.get("hash")
                            .and_then(Value::as_str)
                            .map(|h| h.eq_ignore_ascii_case(DRAND_QUICKNET_CHAIN_HASH_HEX))
                    })
                    .unwrap_or(false);
                if hash_matches {
                    relays_ok += 1;
                    relay_probes.push(DrandRelayProbe {
                        base_url: relay.base_url.clone(),
                        api_version: relay.api_version.to_string(),
                        reachable: true,
                        status: Some(resp.status),
                        error: None,
                    });
                } else {
                    relay_probes.push(DrandRelayProbe {
                        base_url: relay.base_url.clone(),
                        api_version: relay.api_version.to_string(),
                        reachable: false,
                        status: Some(resp.status),
                        error: Some("drand /info chain hash mismatch".to_owned()),
                    });
                }
            }
            Ok(resp) => {
                relay_probes.push(DrandRelayProbe {
                    base_url: relay.base_url.clone(),
                    api_version: relay.api_version.to_string(),
                    reachable: false,
                    status: Some(resp.status),
                    error: Some(format!("HTTP {}", resp.status)),
                });
            }
            Err(err) => {
                relay_probes.push(DrandRelayProbe {
                    base_url: relay.base_url.clone(),
                    api_version: relay.api_version.to_string(),
                    reachable: false,
                    status: None,
                    error: Some(scrub_secret_text(&err)),
                });
            }
        }
    }
    if relays_ok == 0 {
        let details = format_drand_probe_failures(&relay_probes);
        return Err(StewardError::DrandRelayFailed(format!(
            "zero drand quicknet relays answered /info with matching chain hash: [{details}]"
        )));
    }

    let treasury = if let Some(ref tf_path) = cfg.treasury_file {
        let safe_tf = validate_secret_file_path("--treasury-file", tf_path, None, extra_forbidden)?;
        let existing = load_ephemeral_treasury(&safe_tf, extra_forbidden)?;
        if let Some(target_xrp) = cfg.prewarm_xrp {
            let policy = TreasuryPrewarmPolicy {
                target_xrp_drops: target_xrp.saturating_mul(DROPS_PER_XRP),
                ..TreasuryPrewarmPolicy::default()
            };
            let (key, report) = prewarm_testnet_treasury(
                testnet,
                faucet,
                SubmitPolicy::default(),
                existing,
                &policy,
            )?;
            save_ephemeral_treasury(&safe_tf, extra_forbidden, &key)?;
            Some(TreasuryStatusReport {
                address: key.address().to_owned(),
                balance_drops: report.final_balance_drops,
                prewarm: Some(report),
            })
        } else if let Some(key) = existing {
            let bal = query_account_xrp_drops_best_effort(testnet, key.address())?;
            Some(TreasuryStatusReport {
                address: key.address().to_owned(),
                balance_drops: bal,
                prewarm: None,
            })
        } else {
            None
        }
    } else {
        None
    };

    Ok(PreflightReport {
        status: "ok".to_owned(),
        network_id: TESTNET_NETWORK_ID,
        active_rpc_url: testnet.active_rpc_url().to_owned(),
        validated_ledger_index: status.validated_seq,
        complete_ledgers: status.complete_ledgers,
        amendments_enabled: amendments.verified_enabled,
        drand_relays: relay_probes,
        drand_relays_ok: relays_ok,
        treasury,
    })
}

fn query_account_xrp_drops_best_effort<T: Transport>(
    testnet: &Testnet<T>,
    address: &str,
) -> Result<u64, StewardError> {
    match testnet.rpc_call(
        "account_info",
        json!({
            "account": address,
            "ledger_index": "validated"
        }),
    ) {
        Ok(reply) => Ok(reply
            .get("account_data")
            .and_then(|d| d.get("Balance"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)),
        Err(StewardError::Ledger(league_ledger::client::LedgerError::Rpc {
            ref error, ..
        })) if error == "actNotFound" => Ok(0),
        Err(err) => Err(err),
    }
}

/// Opens `<data-dir>/steward.sqlite3` and returns a concise, zero-secret [`DaemonStatusReport`].
pub fn run_status(cfg: &StatusConfig) -> Result<DaemonStatusReport, StewardError> {
    let db_path = cfg.data_dir.join(SQLITE_FILENAME);
    if !db_path.is_file() {
        return Err(StewardError::storage_with_hint(
            "steward SQLite database not found",
            db_path.display().to_string(),
            "check --data-dir / STEWARD_DATA_DIR or initialize a new table state directory with 'league-steward serve'",
        ));
    }
    let store = StewardStore::open(&db_path)?;
    let clock = store.load_table_clock_state()?.ok_or_else(|| {
        StewardError::storage_with_hint(
            "steward database has no table_clock_state row",
            db_path.display().to_string(),
            "verify --data-dir points to a table initialized by 'league-steward serve' with a valid table_clock_state row",
        )
    })?;
    let seats = store.list_seats()?;
    let seats_registered = seats
        .iter()
        .filter(|s| !s.ed25519_pubkey.trim().is_empty())
        .count();
    let bundles = store.list_turn_bundles(clock.turn)?;
    let tx_intents = store.list_tx_intents_for_turn(clock.turn)?;
    let tx_intent_summaries = tx_intents
        .iter()
        .map(|row| DaemonTxIntentSummary {
            step_idx: row.step_idx,
            tx_kind: row.tx_kind.clone(),
            status: row.status.as_str().to_owned(),
            last_ledger_seq: row.last_ledger_seq,
            precomputed_outer_hash: row.precomputed_outer_hash.clone(),
        })
        .collect();
    Ok(DaemonStatusReport {
        table_id: clock.table_id.0,
        turn: clock.turn,
        phase: clock.phase.as_str().to_owned(),
        open_ledger_index: clock.open_ledger_index,
        last_validated_ledger_index: clock.last_validated_ledger_index,
        t_cancel_lock_unix: clock.t_cancel_lock_unix,
        t_commit_close_unix: clock.t_commit_close_unix,
        effective_t_commit_close_unix: clock.effective_t_commit_close_unix,
        next_whisper_tick: clock.next_whisper_tick,
        seats_registered,
        seat_count: seats.len(),
        bundles_for_turn: bundles.len(),
        tx_intents_for_turn: tx_intents.len(),
        tx_intents: tx_intent_summaries,
    })
}

fn fetch_all_account_objects(
    client: &dyn XrplRpcClient,
    address: &str,
) -> Result<Vec<Value>, StewardError> {
    const MAX_ACCOUNT_OBJECTS_PAGES: usize = 64;
    let mut out = Vec::new();
    let mut marker: Option<Value> = None;
    for _ in 0..MAX_ACCOUNT_OBJECTS_PAGES {
        let mut params = json!({
            "account": address,
            "ledger_index": "validated",
            "limit": 200
        });
        if let Some(m) = marker.take() {
            params["marker"] = m;
        }
        let reply = client.rpc_call("account_objects", params)?;
        let arr = reply
            .get("account_objects")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                StewardError::Protocol(format!(
                    "account_objects reply for {address} missing `account_objects` array"
                ))
            })?;
        out.extend(arr.iter().cloned());
        match reply.get("marker") {
            Some(m) if !m.is_null() => marker = Some(m.clone()),
            _ => return Ok(out),
        }
    }
    Err(StewardError::Protocol(format!(
        "account_objects pagination for {address} exceeded {MAX_ACCOUNT_OBJECTS_PAGES} pages with remaining marker"
    )))
}

fn is_missing_tx_rpc_code(code: &str) -> bool {
    matches!(code, "txnNotFound" | "lgrNotFound")
}

fn resolve_escrow_offer_sequence(
    client: &dyn XrplRpcClient,
    prev_tx_hash: &str,
) -> Result<Option<u32>, StewardError> {
    let tx = match client.lookup_tx(prev_tx_hash) {
        Ok(reply) => {
            if let Some(err_code) = reply.get("error").and_then(Value::as_str) {
                if is_missing_tx_rpc_code(err_code) {
                    return Ok(None);
                }
                return Err(StewardError::Protocol(format!(
                    "lookup_tx({prev_tx_hash}) failed with RPC error `{err_code}`"
                )));
            }
            reply
        }
        Err(
            StewardError::Ledger(LedgerError::Rpc { ref error, .. })
            | StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }),
        ) if is_missing_tx_rpc_code(error) => return Ok(None),
        Err(err) => return Err(err),
    };
    let tx_obj = tx.get("tx_json").or_else(|| tx.get("tx")).unwrap_or(&tx);
    let seq = tx_obj
        .get("Sequence")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if seq > 0 {
        return Ok(Some(seq));
    }
    Ok(tx_obj
        .get("TicketSequence")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0))
}

fn build_live_cleanup_plan_with_skipped(
    client: &dyn XrplRpcClient,
    steward_address: &str,
    seat_accounts: &[StandAloneAccount],
    regent_accounts: &[Option<StandAloneAccount>],
    treasury_address: &str,
    recycle_buffer_drops: u64,
) -> Result<(SeasonCleanupPlan, Vec<CleanupSkippedEscrow>, ReserveParams), StewardError> {
    let (reserve_params, _, _) = query_live_reserve_params_best_effort(client);
    let mut plan = SeasonCleanupPlan::new(treasury_address);
    plan.base_reserve_drops = reserve_params.base_reserve_drops;
    plan.owner_reserve_drops = reserve_params.owner_reserve_drops;
    plan.recycle_buffer_drops = recycle_buffer_drops;

    let mut skipped_escrows = Vec::new();
    let mut seen_escrows = BTreeSet::<(String, u32)>::new();
    let mut seen_checks = BTreeSet::<String>::new();
    let mut seen_creds = BTreeSet::<(String, String)>::new();
    let mut seen_oracles = BTreeSet::<u32>::new();
    let mut seen_domains = BTreeSet::<String>::new();

    let mut inspected_addresses = vec![steward_address.to_owned()];
    for seat in seat_accounts {
        inspected_addresses.push(seat.address().to_owned());
    }

    let ledger_reply = client.rpc_call(
        "ledger",
        json!({
            "ledger_index": "validated",
            "transactions": false,
            "expand": false
        }),
    )?;
    let now_ripple_close = ledger_reply
        .get("ledger")
        .and_then(|l| l.get("close_time"))
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            StewardError::Protocol(
                "validated ledger reply missing ledger.close_time during cleanup plan".to_owned(),
            )
        })?;

    for addr in inspected_addresses {
        let objects = match fetch_all_account_objects(client, &addr) {
            Ok(objs) => objs,
            Err(
                StewardError::Ledger(LedgerError::Rpc { ref error, .. })
                | StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }),
            ) if error == "actNotFound" => continue,
            Err(err) => return Err(err),
        };
        for obj in objects {
            let entry_type = obj
                .get("LedgerEntryType")
                .and_then(Value::as_str)
                .unwrap_or("");
            match entry_type {
                "Escrow" => {
                    let cancel_after = obj.get("CancelAfter").and_then(Value::as_u64).unwrap_or(0);
                    let owner = obj
                        .get("Account")
                        .and_then(Value::as_str)
                        .unwrap_or(&addr)
                        .to_owned();
                    if cancel_after > 0 && now_ripple_close <= cancel_after {
                        skipped_escrows.push(CleanupSkippedEscrow {
                            owner_address: owner,
                            cancel_after_ripple: cancel_after,
                            validated_close_time_ripple: now_ripple_close,
                        });
                        continue;
                    }
                    if let Some(prev_hash) = obj.get("PreviousTxnID").and_then(Value::as_str)
                        && let Some(offer_seq) = resolve_escrow_offer_sequence(client, prev_hash)?
                        && seen_escrows.insert((owner.clone(), offer_seq))
                    {
                        plan.escrows.push(CleanupEscrowTarget {
                            owner_address: owner,
                            offer_sequence: offer_seq,
                        });
                    }
                }
                "Check" => {
                    if let Some(check_id) = obj.get("index").and_then(Value::as_str)
                        && seen_checks.insert(check_id.to_owned())
                    {
                        let creator = obj.get("Account").and_then(Value::as_str).unwrap_or("");
                        let dest = obj.get("Destination").and_then(Value::as_str).unwrap_or("");
                        if let Some(seat_idx) = seat_accounts
                            .iter()
                            .position(|s| s.address() == creator || s.address() == dest)
                        {
                            plan.check_signers.insert(check_id.to_owned(), seat_idx);
                        }
                        plan.check_ids.push(check_id.to_owned());
                    }
                }
                "Credential" => {
                    let issuer = obj.get("Issuer").and_then(Value::as_str).unwrap_or("");
                    if issuer == steward_address
                        && let Some(subject) = obj.get("Subject").and_then(Value::as_str)
                        && let Some(cred_hex) = obj.get("CredentialType").and_then(Value::as_str)
                        && let Ok(bytes) = hex::decode(cred_hex)
                        && let Ok(ascii) = String::from_utf8(bytes)
                        && seen_creds.insert((subject.to_owned(), ascii.clone()))
                    {
                        plan.credentials.push(CleanupCredentialTarget {
                            subject_address: subject.to_owned(),
                            credential_type_ascii: ascii,
                        });
                    }
                }
                "Oracle" => {
                    let owner = obj.get("Owner").and_then(Value::as_str).unwrap_or("");
                    if owner == steward_address
                        && let Some(doc_id) = obj
                            .get("OracleDocumentID")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                        && seen_oracles.insert(doc_id)
                    {
                        plan.oracle_document_ids.push(doc_id);
                    }
                }
                "PermissionedDomain" => {
                    let owner = obj.get("Owner").and_then(Value::as_str).unwrap_or("");
                    if owner == steward_address
                        && let Some(domain_id) = obj.get("index").and_then(Value::as_str)
                        && seen_domains.insert(domain_id.to_owned())
                    {
                        plan.domain_ids.push(domain_id.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    for (seat_idx, reg_opt) in regent_accounts.iter().enumerate() {
        if let Some(reg) = reg_opt {
            plan.delegations.push(CleanupDelegationTarget {
                seat_index: seat_idx,
                regent_address: reg.address().to_owned(),
            });
        }
    }
    Ok((plan, skipped_escrows, reserve_params))
}

fn project_account_sweep(
    client: &dyn XrplRpcClient,
    account_address: &str,
    role: &str,
    treasury_address: &str,
    reserve_params: &ReserveParams,
    recycle_buffer_drops: u64,
    sweep_fee_drops: u64,
) -> Result<CleanupProjectedSweep, StewardError> {
    if account_address == treasury_address {
        return Ok(CleanupProjectedSweep {
            account_address: account_address.to_owned(),
            role: role.to_owned(),
            balance_drops: 0,
            owner_count: 0,
            projected_sweepable_drops: 0,
        });
    }
    let info = match client.rpc_call(
        "account_info",
        json!({
            "account": account_address,
            "ledger_index": "validated"
        }),
    ) {
        Ok(reply) => reply,
        Err(
            StewardError::Ledger(LedgerError::Rpc { ref error, .. })
            | StewardError::StandAlone(StandAloneError::Rpc { ref error, .. }),
        ) if error == "actNotFound" => {
            return Ok(CleanupProjectedSweep {
                account_address: account_address.to_owned(),
                role: role.to_owned(),
                balance_drops: 0,
                owner_count: 0,
                projected_sweepable_drops: 0,
            });
        }
        Err(err) => return Err(err),
    };
    let Some(data) = info.get("account_data") else {
        return Ok(CleanupProjectedSweep {
            account_address: account_address.to_owned(),
            role: role.to_owned(),
            balance_drops: 0,
            owner_count: 0,
            projected_sweepable_drops: 0,
        });
    };
    let balance_drops = data
        .get("Balance")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let owner_count = data.get("OwnerCount").and_then(Value::as_u64).unwrap_or(0);
    let projected_sweepable_drops = compute_sweepable_xrp_drops(
        balance_drops,
        owner_count,
        reserve_params.base_reserve_drops,
        reserve_params.owner_reserve_drops,
        recycle_buffer_drops,
        sweep_fee_drops,
    );
    Ok(CleanupProjectedSweep {
        account_address: account_address.to_owned(),
        role: role.to_owned(),
        balance_drops,
        owner_count,
        projected_sweepable_drops,
    })
}

fn sweep_steward_excess_xrp(
    client: &dyn XrplRpcClient,
    submitter: &TestnetSubmitter,
    steward: &StandAloneAccount,
    treasury_address: &str,
    fallback_reserve: &ReserveParams,
    recycle_buffer_drops: u64,
) -> Result<u64, StewardError> {
    if steward.address() == treasury_address {
        return Ok(0);
    }
    let (live_params, has_live_base, has_live_inc) = query_live_reserve_params_best_effort(client);
    let effective_params = ReserveParams {
        base_reserve_drops: if has_live_base {
            live_params.base_reserve_drops
        } else {
            fallback_reserve.base_reserve_drops
        },
        owner_reserve_drops: if has_live_inc {
            live_params.owner_reserve_drops
        } else {
            fallback_reserve.owner_reserve_drops
        },
        base_fee_drops: live_params.base_fee_drops,
        ..*fallback_reserve
    };
    let info = client.rpc_call(
        "account_info",
        json!({
            "account": steward.address(),
            "ledger_index": "validated"
        }),
    )?;
    let Some(data) = info.get("account_data") else {
        return Ok(0);
    };
    let balance_drops = data
        .get("Balance")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let owner_count = data.get("OwnerCount").and_then(Value::as_u64).unwrap_or(0);
    let fee_headroom =
        DEFAULT_ESCROW_FINISH_FEE_DROPS.max(effective_params.base_fee_drops.saturating_mul(2));
    let sweepable = compute_sweepable_xrp_drops(
        balance_drops,
        owner_count,
        effective_params.base_reserve_drops,
        effective_params.owner_reserve_drops,
        recycle_buffer_drops,
        fee_headroom,
    );
    if sweepable == 0 {
        return Ok(0);
    }
    let tx = json!({
        "TransactionType": "Payment",
        "Account": steward.address(),
        "Destination": treasury_address,
        "Amount": sweepable.to_string()
    });
    let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, true)?;
    if receipt.engine_result != "tesSUCCESS" {
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Payment".to_owned(),
            result: receipt.engine_result,
        }));
    }
    Ok(sweepable)
}

/// Executes ordered 3-wave between-season cleanup (`0` `AccountDelete`, seat-signed `CheckCancel`,
/// expired `EscrowCancel`, and Steward excess XRP reclaim) back to `treasury_address` using the
/// default `2 XRP` recycle buffer (`DEFAULT_RECYCLE_BUFFER_DROPS`).
pub fn run_cleanup_with_client(
    client: &dyn XrplRpcClient,
    submitter: &TestnetSubmitter,
    keyring: &StewardKeyRing,
    treasury_address: &str,
) -> Result<DaemonCleanupReport, StewardError> {
    run_cleanup_with_client_and_buffer(
        client,
        submitter,
        keyring,
        treasury_address,
        DEFAULT_RECYCLE_BUFFER_DROPS,
    )
}

/// Executes ordered 3-wave between-season cleanup with an explicit `recycle_buffer_drops` floor
/// retained per recycled account and live `server_info` reserve/fee calibration.
pub fn run_cleanup_with_client_and_buffer(
    client: &dyn XrplRpcClient,
    submitter: &TestnetSubmitter,
    keyring: &StewardKeyRing,
    treasury_address: &str,
    recycle_buffer_drops: u64,
) -> Result<DaemonCleanupReport, StewardError> {
    let (plan, _, reserve_params) = build_live_cleanup_plan_with_skipped(
        client,
        keyring.steward_account.address(),
        &keyring.seat_accounts,
        &keyring.regent_accounts,
        treasury_address,
        recycle_buffer_drops,
    )?;
    let cleanup = execute_three_wave_cleanup(
        client,
        submitter,
        &keyring.steward_account,
        &keyring.seat_accounts,
        &keyring.regent_accounts,
        &plan,
    )?;
    let steward_xrp_swept_drops = sweep_steward_excess_xrp(
        client,
        submitter,
        &keyring.steward_account,
        treasury_address,
        &reserve_params,
        recycle_buffer_drops,
    )?;
    let total_xrp_swept_drops = cleanup
        .xrp_swept_drops
        .saturating_add(steward_xrp_swept_drops);
    Ok(DaemonCleanupReport {
        cleanup,
        steward_xrp_swept_drops,
        total_xrp_swept_drops,
        treasury_address: treasury_address.to_owned(),
    })
}

/// Queries live XRPL state without signing or submitting any XRPL transaction and returns a
/// secret-free [`DaemonCleanupDryRunReport`] preview of planned waves, skipped unexpired escrows,
/// per-seat positive IOU clawbacks, and projected excess liquid XRP sweeps.
pub fn run_cleanup_dry_run_with_client(
    client: &dyn XrplRpcClient,
    keyring: &StewardKeyRing,
    treasury_address: &str,
    recycle_buffer_drops: u64,
) -> Result<DaemonCleanupDryRunReport, StewardError> {
    let steward_address = keyring.steward_account.address();
    let (plan, skipped_unexpired_escrows, reserve_params) = build_live_cleanup_plan_with_skipped(
        client,
        steward_address,
        &keyring.seat_accounts,
        &keyring.regent_accounts,
        treasury_address,
        recycle_buffer_drops,
    )?;

    let mut positive_iou_clawbacks = Vec::new();
    for seat in &keyring.seat_accounts {
        let ious = collect_positive_steward_ious_for_seat(client, steward_address, seat.address())?;
        for (currency, balance_milli) in ious {
            positive_iou_clawbacks.push(CleanupPlannedClawback {
                seat_address: seat.address().to_owned(),
                currency,
                balance_milli,
            });
        }
    }

    let seat_fee_headroom = 100_u64.max(reserve_params.base_fee_drops.saturating_mul(2));
    let steward_fee_headroom =
        DEFAULT_ESCROW_FINISH_FEE_DROPS.max(reserve_params.base_fee_drops.saturating_mul(2));
    let mut projected_account_sweeps = Vec::new();
    for seat in &keyring.seat_accounts {
        projected_account_sweeps.push(project_account_sweep(
            client,
            seat.address(),
            "seat",
            treasury_address,
            &reserve_params,
            recycle_buffer_drops,
            seat_fee_headroom,
        )?);
    }
    for reg in keyring.regent_accounts.iter().flatten() {
        projected_account_sweeps.push(project_account_sweep(
            client,
            reg.address(),
            "regent",
            treasury_address,
            &reserve_params,
            recycle_buffer_drops,
            seat_fee_headroom,
        )?);
    }
    projected_account_sweeps.push(project_account_sweep(
        client,
        steward_address,
        "steward",
        treasury_address,
        &reserve_params,
        recycle_buffer_drops,
        steward_fee_headroom,
    )?);

    let projected_total_xrp_swept_drops = projected_account_sweeps.iter().fold(0_u64, |acc, s| {
        acc.saturating_add(s.projected_sweepable_drops)
    });

    Ok(DaemonCleanupDryRunReport {
        dry_run: true,
        treasury_address: treasury_address.to_owned(),
        reserve_params,
        recycle_buffer_drops,
        plan,
        skipped_unexpired_escrows,
        positive_iou_clawbacks,
        projected_account_sweeps,
        projected_total_xrp_swept_drops,
        tx_submitted: 0,
    })
}

/// Probes `GET <cfg.url>/v1/healthz` over loopback HTTP, verifying HTTP `200` and `"status": "ok"`.
pub fn run_healthcheck(cfg: &HealthcheckConfig) -> Result<TableHealthStatus, StewardError> {
    let normalized = require_loopback_http_url(&cfg.url)
        .map_err(|e| StewardError::cli_usage(format!("invalid loopback healthcheck URL: {e}")))?;
    let endpoint = format!("{normalized}v1/healthz");
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(cfg.timeout_secs.max(1))))
        .build()
        .new_agent();

    let attempts = cfg.retries.max(1);
    let mut last_err = String::new();
    for attempt in 0..attempts {
        match agent.get(&endpoint).call() {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(16 * 1024)
                    .read_to_string()
                    .unwrap_or_default();
                if status == 200 {
                    match serde_json::from_str::<TableHealthStatus>(&body) {
                        Ok(parsed) if parsed.status == "ok" => return Ok(parsed),
                        Ok(parsed) => {
                            last_err = format!("healthz status `{}` != `ok`", parsed.status);
                        }
                        Err(e) => {
                            last_err = format!("malformed healthz JSON: {e}");
                        }
                    }
                } else {
                    let scrubbed_detail = extract_scrubbed_healthz_error(&body);
                    if scrubbed_detail.is_empty() {
                        last_err = format!("healthz returned HTTP {status}");
                    } else {
                        last_err = format!("healthz returned HTTP {status}: {scrubbed_detail}");
                    }
                }
            }
            Err(err) => {
                last_err = format!("healthz request failed: {err}");
            }
        }
        if attempt + 1 < attempts && cfg.retry_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(cfg.retry_delay_ms));
        }
    }
    Err(StewardError::healthcheck_failed(attempts, last_err))
}

fn run_live_command(cmd: DaemonCommand, stdout: &mut dyn Write) -> Result<(), StewardError> {
    match cmd {
        DaemonCommand::Help => {
            let _ = write!(stdout, "{USAGE_TEXT}");
            Ok(())
        }
        DaemonCommand::Version => {
            let _ = writeln!(stdout, "league-steward {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        DaemonCommand::Status(cfg) => {
            let report = run_status(&cfg)?;
            let text = serde_json::to_string_pretty(&report)
                .map_err(|e| StewardError::Protocol(format!("serialize status: {e}")))?;
            let _ = writeln!(stdout, "{text}");
            Ok(())
        }
        DaemonCommand::Healthcheck(cfg) => {
            let health = run_healthcheck(&cfg)?;
            let text = serde_json::to_string_pretty(&health)
                .map_err(|e| StewardError::Protocol(format!("serialize healthz: {e}")))?;
            let _ = writeln!(stdout, "{text}");
            Ok(())
        }
        DaemonCommand::Serve(cfg) => run_serve_live(&cfg, stdout),
        DaemonCommand::Preflight(cfg) => run_preflight_live(&cfg, stdout),
        DaemonCommand::Cleanup(cfg) => run_cleanup_live(&cfg, stdout),
        DaemonCommand::Reconcile(cfg) => run_reconcile_live(&cfg, stdout),
    }
}

fn resolve_testnet_treasury_account<T: Transport, F: FaucetTransport>(
    testnet: &Testnet<T>,
    faucet: &F,
    cfg: &ServeConfig,
) -> Result<StandAloneAccount, StewardError> {
    let safe_tf = validate_secret_file_path(
        "--treasury-file",
        &cfg.treasury_file,
        Some(&cfg.data_dir),
        &[],
    )?;
    let existing = load_ephemeral_treasury(&safe_tf, &[cfg.data_dir.as_path()])?;
    if cfg.auto_prewarm_xrp > 0 {
        let policy = TreasuryPrewarmPolicy {
            target_xrp_drops: cfg.auto_prewarm_xrp.saturating_mul(DROPS_PER_XRP),
            ..TreasuryPrewarmPolicy::default()
        };
        let (key, report) =
            prewarm_testnet_treasury(testnet, faucet, SubmitPolicy::default(), existing, &policy)?;
        if !report.reused_existing_treasury {
            save_ephemeral_treasury(&safe_tf, &[cfg.data_dir.as_path()], &key)?;
        }
        key.clone_account()
    } else {
        existing
            .ok_or_else(|| {
                StewardError::storage_with_hint(
                    "missing Testnet Master Treasury file while --auto-prewarm-xrp=0",
                    safe_tf.display().to_string(),
                    "run 'league-steward preflight --treasury-file <path> --prewarm-xrp 400' first, verify --treasury-file / STEWARD_TREASURY_FILE, or remove --auto-prewarm-xrp=0",
                )
            })?
            .clone_account()
    }
}

fn ensure_drand_round_within_wait_budget(
    round: u64,
    now_unix: u64,
    max_future_wait_secs: u64,
) -> Result<(), StewardError> {
    let round_unix = drand_quicknet_round_timestamp(round)?;
    let wait_secs = round_unix.saturating_sub(now_unix);
    if wait_secs > max_future_wait_secs {
        return Err(StewardError::Protocol(format!(
            "refusing blocking drand fetch for future round {round} ({wait_secs}s ahead > {max_future_wait_secs}s max wait)"
        )));
    }
    Ok(())
}

fn fetch_live_drand_signature_bounded(
    drand: &DrandQuicknetClient,
    round: u64,
    max_future_wait_secs: u64,
) -> Result<Vec<u8>, StewardError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    ensure_drand_round_within_wait_budget(round, now_unix, max_future_wait_secs)?;
    drand.fetch_round(round).map(|p| p.signature)
}

struct SignalStopGuard {
    stop_flag: Arc<AtomicBool>,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SignalStopGuard {
    fn flag(&self) -> &AtomicBool {
        &self.stop_flag
    }
}

impl Drop for SignalStopGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_signal_stop_watcher() -> Result<SignalStopGuard, StewardError> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag_bg = Arc::clone(&stop_flag);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            StewardError::Protocol(format!("failed starting Steward signal runtime: {e}"))
        })?;
    let handle = std::thread::Builder::new()
        .name("steward-signal-watcher".to_owned())
        .spawn(move || {
            rt.block_on(async move {
                use std::future::Future as _;
                let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
                let mut ctrl_c_done = false;
                let mut shutdown_changed = std::pin::pin!(shutdown_rx.changed());
                #[cfg(unix)]
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                let triggered = std::future::poll_fn(|cx| {
                    if shutdown_changed.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(false);
                    }
                    if !ctrl_c_done {
                        match ctrl_c.as_mut().poll(cx) {
                            std::task::Poll::Ready(Ok(())) => {
                                return std::task::Poll::Ready(true);
                            }
                            std::task::Poll::Ready(Err(_)) => {
                                ctrl_c_done = true;
                            }
                            std::task::Poll::Pending => {}
                        }
                    }
                    #[cfg(unix)]
                    if let Some(ref mut term) = sigterm
                        && term.poll_recv(cx).is_ready()
                    {
                        return std::task::Poll::Ready(true);
                    }
                    std::task::Poll::Pending
                })
                .await;
                if triggered {
                    flag_bg.store(true, Ordering::Relaxed);
                }
            });
        })
        .map_err(|e| {
            StewardError::Protocol(format!("failed spawning Steward signal watcher: {e}"))
        })?;
    Ok(SignalStopGuard {
        stop_flag,
        shutdown_tx: Some(shutdown_tx),
        handle: Some(handle),
    })
}

fn run_serve_live(cfg: &ServeConfig, stdout: &mut dyn Write) -> Result<(), StewardError> {
    let signal_guard = spawn_signal_stop_watcher()?;
    match cfg.backend {
        DaemonBackend::Standalone => {
            let url = cfg.rpc_url.as_deref().ok_or_else(|| {
                StewardError::Protocol("--backend standalone requires --rpc-url".to_owned())
            })?;
            let client = StandAlone::connect_loopback(url, Duration::from_secs(15))?;
            let drand = DrandQuicknetClient::live();
            let _ = run_serve_with_client(
                &client,
                cfg,
                |round| {
                    fetch_live_drand_signature_bounded(&drand, round, MAX_DRAND_FUTURE_WAIT_SECS)
                },
                Some(signal_guard.flag()),
                stdout,
            )?;
            Ok(())
        }
        DaemonBackend::Testnet => {
            let testnet = Testnet::connect_failover()?;
            let _ = testnet.verify_required_amendments()?;
            let faucet = UreqFaucetTransport::new();
            let treasury_account = resolve_testnet_treasury_account(&testnet, &faucet, cfg)?;
            let ledger_client = TestnetLedgerClient::new(&testnet, treasury_account);
            let drand = DrandQuicknetClient::live();
            let _ = run_serve_with_client(
                &ledger_client,
                cfg,
                |round| {
                    fetch_live_drand_signature_bounded(&drand, round, MAX_DRAND_FUTURE_WAIT_SECS)
                },
                Some(signal_guard.flag()),
                stdout,
            )?;
            Ok(())
        }
    }
}

fn run_preflight_live(cfg: &PreflightConfig, stdout: &mut dyn Write) -> Result<(), StewardError> {
    let testnet = Testnet::<Ureq>::connect_failover()?;
    let relays = default_drand_quicknet_relays();
    let drand_transport = UreqDrandTransport::new();
    let faucet = UreqFaucetTransport::new();
    let report =
        run_preflight_with_clients(&testnet, &relays, &drand_transport, &faucet, cfg, &[])?;
    let text = serde_json::to_string_pretty(&report)
        .map_err(|e| StewardError::Protocol(format!("serialize preflight: {e}")))?;
    let _ = writeln!(stdout, "{}", scrub_secret_text(&text));
    Ok(())
}

fn run_cleanup_live(cfg: &CleanupConfig, stdout: &mut dyn Write) -> Result<(), StewardError> {
    let recycle_buffer_drops = cfg
        .recycle_buffer_xrp
        .checked_mul(DROPS_PER_XRP)
        .ok_or_else(|| {
            StewardError::cli_usage(format!(
                "--recycle-buffer-xrp {} overflows drop conversion",
                cfg.recycle_buffer_xrp
            ))
        })?;
    let network_id = cfg.backend.expected_network_id();
    let keyring = load_steward_keyring(&cfg.keyring_file, &cfg.data_dir, network_id)?;
    let text = match cfg.backend {
        DaemonBackend::Standalone => {
            let url = cfg.rpc_url.as_deref().ok_or_else(|| {
                StewardError::cli_usage("--backend standalone requires --rpc-url")
            })?;
            let client = StandAlone::connect_loopback(url, Duration::from_secs(15))?;
            if cfg.dry_run {
                let preview = run_cleanup_dry_run_with_client(
                    &client,
                    &keyring,
                    GENESIS_ACCOUNT_ADDRESS,
                    recycle_buffer_drops,
                )?;
                serde_json::to_string_pretty(&preview).map_err(|e| {
                    StewardError::Protocol(format!("serialize cleanup dry-run: {e}"))
                })?
            } else {
                let submitter = TestnetSubmitter::new(SubmitPolicy {
                    poll_interval: Duration::ZERO,
                    max_polls_per_attempt: 4,
                    ..SubmitPolicy::default()
                });
                let report = run_cleanup_with_client_and_buffer(
                    &client,
                    &submitter,
                    &keyring,
                    GENESIS_ACCOUNT_ADDRESS,
                    recycle_buffer_drops,
                )?;
                serde_json::to_string_pretty(&report)
                    .map_err(|e| StewardError::Protocol(format!("serialize cleanup: {e}")))?
            }
        }
        DaemonBackend::Testnet => {
            let safe_tf = validate_secret_file_path(
                "--treasury-file",
                &cfg.treasury_file,
                Some(&cfg.data_dir),
                &[],
            )?;
            let treasury = load_ephemeral_treasury(&safe_tf, &[cfg.data_dir.as_path()])?
                .ok_or_else(|| {
                    StewardError::storage_with_hint(
                        "Testnet Master Treasury file not found for cleanup",
                        safe_tf.display().to_string(),
                        "verify --treasury-file / STEWARD_TREASURY_FILE points to the Testnet treasury file from 'serve' (or run 'league-steward preflight --treasury-file <path> --prewarm-xrp 400')",
                    )
                })?;
            let testnet = Testnet::<Ureq>::connect_failover()?;
            if cfg.dry_run {
                let preview = run_cleanup_dry_run_with_client(
                    &testnet,
                    &keyring,
                    treasury.address(),
                    recycle_buffer_drops,
                )?;
                serde_json::to_string_pretty(&preview).map_err(|e| {
                    StewardError::Protocol(format!("serialize cleanup dry-run: {e}"))
                })?
            } else {
                let submitter = TestnetSubmitter::new(SubmitPolicy::default());
                let report = run_cleanup_with_client_and_buffer(
                    &testnet,
                    &submitter,
                    &keyring,
                    treasury.address(),
                    recycle_buffer_drops,
                )?;
                serde_json::to_string_pretty(&report)
                    .map_err(|e| StewardError::Protocol(format!("serialize cleanup: {e}")))?
            }
        }
    };
    let _ = writeln!(stdout, "{}", scrub_secret_text(&text));
    Ok(())
}

fn run_reconcile_live(cfg: &ReconcileConfig, stdout: &mut dyn Write) -> Result<(), StewardError> {
    let report = match cfg.backend {
        DaemonBackend::Standalone => {
            let url = cfg.rpc_url.as_deref().ok_or_else(|| {
                StewardError::cli_usage("--backend standalone requires --rpc-url")
            })?;
            let client = StandAlone::connect_loopback(url, Duration::from_secs(15))?;
            run_reconcile_with_client(&client, cfg)?
        }
        DaemonBackend::Testnet => {
            let testnet = Testnet::<Ureq>::connect_failover()?;
            run_reconcile_with_client(&testnet, cfg)?
        }
    };
    let text = serde_json::to_string_pretty(&report)
        .map_err(|e| StewardError::Protocol(format!("serialize reconcile: {e}")))?;
    let _ = writeln!(stdout, "{}", scrub_secret_text(&text));
    Ok(())
}

/// Executes the `league-steward` CLI with injected arguments, environment reader, and streams,
/// returning a POSIX exit code (`0` ok, `1` usage/guard error, `2` runtime error).
pub fn execute_cli<E>(
    args: &[String],
    env_reader: E,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32
where
    E: FnMut(&str) -> Option<String>,
{
    let cmd = match parse_cli_args(args, env_reader) {
        Ok(c) => c,
        Err(err) => {
            let se = err.to_structured_error();
            let _ = writeln!(stderr, "{}", scrub_secret_text(&se.format_text()));
            let _ = writeln!(stderr, "Run 'league-steward --help' for usage.");
            return EXIT_USER_ERROR;
        }
    };
    match run_live_command(cmd, stdout) {
        Ok(()) => EXIT_OK,
        Err(err) => {
            let se = err.to_structured_error();
            let _ = writeln!(stderr, "{}", scrub_secret_text(&se.format_text()));
            EXIT_RUNTIME_ERROR
        }
    }
}

/// Entrypoint called by the thin `src/bin/league-steward.rs` binary wrapper.
pub fn run_cli_main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = execute_cli(
        &args,
        |name| std::env::var(name).ok(),
        &mut stdout,
        &mut stderr,
    );
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drand::DrandHttpResponse;
    use crate::ledger_client::{FaucetHttpResponse, TestnetFundingConfig};
    use crate::steward::tests::ScriptedXrplNode;
    use crate::store::{
        TableClockPhase, TableClockStateRow, TxIntentStatus, TxIntentTickets, XrplTxIntentRow,
    };
    use league_core::SealedOrderBundle;
    use league_relay::{GameTableLoopbackClient, LocalKeyStore};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::net::TcpListener;
    use std::time::Instant;

    fn must<T, E: std::fmt::Display>(res: Result<T, E>, label: &str) -> T {
        res.unwrap_or_else(|e| panic!("{label}: {e}"))
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ml_daemon_{prefix}_{}_{seq}_{nanos}",
                std::process::id()
            ));
            must(fs::create_dir_all(&path), "create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Deserialize)]
    struct QuicknetVec {
        round: u64,
        signature: String,
    }

    #[derive(Deserialize)]
    struct QuicknetFile {
        beacons: Vec<QuicknetVec>,
    }

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn vendored_exact_quicknet_sig(round: u64) -> Result<Vec<u8>, StewardError> {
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

    fn run_cli_capture(args: &[&str], env: &BTreeMap<&str, &str>) -> (i32, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_cli(
            &owned,
            |k| env.get(k).map(|v| (*v).to_owned()),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    /// Minimal loopback HTTP/1.1 JSON-RPC server hosting `ScriptedXrplNode` so `StandAlone::connect_loopback`
    /// runs 100% offline against real `ureq` HTTP transport.
    struct LoopbackMockXrplServer {
        url: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LoopbackMockXrplServer {
        fn start() -> Self {
            let listener = must(TcpListener::bind(("127.0.0.1", 0)), "bind mock xrpld");
            let port = must(listener.local_addr(), "mock xrpld addr").port();
            must(listener.set_nonblocking(true), "nonblocking mock xrpld");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                let node = ScriptedXrplNode::new();
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut reader = BufReader::new(
                                stream
                                    .try_clone()
                                    .unwrap_or_else(|e| panic!("clone stream: {e}")),
                            );
                            let mut content_len: usize = 0;
                            let mut line = String::new();
                            loop {
                                line.clear();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 && reader.read_exact(&mut body).is_err() {
                                continue;
                            }
                            let reply_json = match serde_json::from_slice::<Value>(&body) {
                                Ok(req_json) => node
                                    .post("http://127.0.0.1:5005/", &req_json)
                                    .unwrap_or_else(|e| json!({ "result": { "error": e } })),
                                Err(e) => json!({ "result": { "error": e.to_string() } }),
                            };
                            let resp_bytes = reply_json.to_string().into_bytes();
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                resp_bytes.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(&resp_bytes);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://127.0.0.1:{port}"),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LoopbackMockXrplServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn cli_parsing_env_fallbacks_and_fail_closed_security_guards() {
        let empty_env = BTreeMap::new();

        // --help, -h, --version, -V
        let (c_help, o_help, e_help) = run_cli_capture(&["--help"], &empty_env);
        assert_eq!(c_help, EXIT_OK);
        assert!(o_help.contains("league-steward serve"));
        assert!(e_help.is_empty());

        let (c_sub_help, o_sub_help, _) = run_cli_capture(&["serve", "-h"], &empty_env);
        assert_eq!(c_sub_help, EXIT_OK);
        assert!(o_sub_help.contains("--bind-host"));

        let (c_ver, o_ver, _) = run_cli_capture(&["--version"], &empty_env);
        assert_eq!(c_ver, EXIT_OK);
        assert_eq!(
            o_ver.trim(),
            format!("league-steward {}", env!("CARGO_PKG_VERSION"))
        );

        let (c_vshort, o_vshort, _) = run_cli_capture(&["-V"], &empty_env);
        assert_eq!(c_vshort, EXIT_OK);
        assert!(o_vshort.contains("league-steward "));

        // Missing or unknown subcommand -> EXIT_USER_ERROR (1)
        let (c_empty, _, e_empty) = run_cli_capture(&[], &empty_env);
        assert_eq!(c_empty, EXIT_USER_ERROR);
        assert!(e_empty.contains("missing subcommand"));

        let (c_bad_sub, _, e_bad_sub) = run_cli_capture(&["bogus"], &empty_env);
        assert_eq!(c_bad_sub, EXIT_USER_ERROR);
        assert!(e_bad_sub.contains("unknown subcommand"));

        // Fail-closed loopback bind host validation
        assert_eq!(
            must(validate_loopback_bind_host("127.0.0.1"), "v4"),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            must(validate_loopback_bind_host("localhost"), "localhost"),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert!(must(validate_loopback_bind_host("::1"), "v6").is_loopback());
        assert!(must(validate_loopback_bind_host("[::1]"), "bracket v6").is_loopback());

        for bad_host in [
            "",
            "0.0.0.0",
            "::",
            "[::]",
            "192.168.1.5",
            "10.0.0.1",
            "8.8.8.8",
            "table.example.invalid",
        ] {
            let err = validate_loopback_bind_host(bad_host)
                .err()
                .unwrap_or_else(|| panic!("expected refusal for {bad_host}"));
            let msg = err.to_string();
            assert!(
                msg.contains("Caddy 2") && msg.contains(":443"),
                "expected Caddy 2 :443 hint for `{bad_host}`, got: {msg}"
            );
        }

        // STEWARD_* environment fallback and CLI override
        let tmp = TempDirGuard::new("cli_parse");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_path = secrets_dir.join("keyring.json");
        let treasury_path = secrets_dir.join("treasury.json");
        let stop_path = tmp.path().join("stop.flag");
        let data_s = data_dir.to_string_lossy().into_owned();
        let kr_s = keyring_path.to_string_lossy().into_owned();
        let tr_s = treasury_path.to_string_lossy().into_owned();
        let stop_s = stop_path.to_string_lossy().into_owned();

        let mut env_map = BTreeMap::new();
        env_map.insert("STEWARD_BIND_HOST", "localhost");
        env_map.insert("STEWARD_PORT", "8499");
        env_map.insert("STEWARD_BACKEND", "standalone");
        env_map.insert("STEWARD_RPC_URL", "http://127.0.0.1:5005");
        env_map.insert("STEWARD_TABLE_ID", "42");
        env_map.insert("STEWARD_SEATS", "5");
        env_map.insert("STEWARD_HUMAN_SEATS", "0,2,4");
        env_map.insert("STEWARD_PRESET", "live-club");
        env_map.insert("STEWARD_CLOCK_SCALE", "4");
        env_map.insert("STEWARD_LAYOUT_SEED", "77");
        env_map.insert("STEWARD_DATA_DIR", data_s.as_str());
        env_map.insert("STEWARD_KEYRING_FILE", kr_s.as_str());
        env_map.insert("STEWARD_TREASURY_FILE", tr_s.as_str());
        env_map.insert("STEWARD_AUTO_PREWARM_XRP", "500");
        env_map.insert("STEWARD_MAX_TURNS", "3");
        env_map.insert("STEWARD_STOP_FILE", stop_s.as_str());

        let parsed = must(
            parse_cli_args(&["serve".to_owned()], |k| {
                env_map.get(k).map(|v| (*v).to_owned())
            }),
            "parse serve from env",
        );
        match parsed {
            DaemonCommand::Serve(cfg) => {
                assert_eq!(cfg.bind_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
                assert_eq!(cfg.port, 8499);
                assert_eq!(cfg.backend, DaemonBackend::Standalone);
                assert_eq!(cfg.rpc_url.as_deref(), Some("http://127.0.0.1:5005/"));
                assert_eq!(cfg.table_id, 42);
                assert_eq!(cfg.seats, 5);
                assert_eq!(cfg.human_seats, vec![0, 2, 4]);
                assert_eq!(cfg.preset, TurnPacePreset::LiveClub);
                assert_eq!(cfg.clock_scale, 4);
                assert_eq!(cfg.layout_seed, 77);
                assert_eq!(cfg.auto_prewarm_xrp, 500);
                assert_eq!(cfg.max_turns, Some(3));
                assert_eq!(cfg.stop_file.as_deref(), Some(stop_path.as_path()));
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        // CLI inline `--flag=value` overrides env
        let cli_override = [
            "serve",
            "--bind-host=127.0.0.1",
            "--port=8471",
            "--backend=testnet",
            "--table-id=7",
            "--seats=6",
            "--human-seats=",
            "--preset=season",
            "--clock-scale=2",
            "--layout-seed=9",
            "--auto-prewarm-xrp=0",
            "--max-turns=2",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect::<Vec<_>>();
        let mut testnet_env = env_map.clone();
        testnet_env.remove("STEWARD_RPC_URL");
        let parsed_cli = must(
            parse_cli_args(&cli_override, |k| {
                testnet_env.get(k).map(|v| (*v).to_owned())
            }),
            "parse cli override",
        );
        match parsed_cli {
            DaemonCommand::Serve(cfg) => {
                assert_eq!(cfg.port, 8471);
                assert_eq!(cfg.backend, DaemonBackend::Testnet);
                assert!(cfg.rpc_url.is_none());
                assert_eq!(cfg.table_id, 7);
                assert_eq!(cfg.seats, 6);
                assert!(cfg.human_seats.is_empty());
                assert_eq!(cfg.preset, TurnPacePreset::SeasonMode);
                assert_eq!(cfg.clock_scale, 2);
                assert_eq!(cfg.layout_seed, 9);
                assert_eq!(cfg.auto_prewarm_xrp, 0);
                assert_eq!(cfg.max_turns, Some(2));
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        // Fail-closed containment: keyring or treasury inside data_dir or current git repo MUST fail!
        let kr_in_data = data_dir.join("keyring.json");
        let tr_in_data = data_dir.join("sub").join("treasury.json");
        let kr_in_repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("keyring.json");
        assert!(
            validate_secret_file_path("--keyring-file", &kr_in_data, Some(&data_dir), &[]).is_err()
        );
        assert!(
            validate_secret_file_path("--treasury-file", &tr_in_data, Some(&data_dir), &[])
                .is_err()
        );
        assert!(
            validate_secret_file_path("--keyring-file", &kr_in_repo, Some(&data_dir), &[]).is_err()
        );
        assert!(validate_secret_file_path("--keyring-file", Path::new(""), None, &[]).is_err());

        // Exercise CLI validation error paths across every subcommand
        let kr_in_data_s = kr_in_data.to_string_lossy().into_owned();
        let bad_cases: Vec<Vec<&str>> = vec![
            vec!["serve", "--bind-host", "0.0.0.0"],
            vec!["serve", "--port", "abc"],
            vec!["serve", "--backend", "mainnet"],
            vec![
                "serve",
                "--backend",
                "testnet",
                "--rpc-url",
                "http://127.0.0.1:5005",
            ],
            vec!["serve", "--backend", "standalone"],
            vec![
                "serve",
                "--backend",
                "standalone",
                "--rpc-url",
                "http://10.0.0.1:5005",
            ],
            vec!["serve", "--table-id", "0"],
            vec!["serve", "--table-id", "bad"],
            vec!["serve", "--seats", "3"],
            vec!["serve", "--seats", "7"],
            vec!["serve", "--seats", "bad"],
            vec!["serve", "--seats", "4", "--human-seats", "4"],
            vec!["serve", "--human-seats", "0,,1"],
            vec!["serve", "--human-seats", "x"],
            vec!["serve", "--preset", "turbo"],
            vec!["serve", "--clock-scale", "0"],
            vec!["serve", "--clock-scale", "bad"],
            vec!["serve", "--layout-seed", "bad"],
            vec!["serve", "--auto-prewarm-xrp", "bad"],
            vec!["serve", "--max-turns", "0"],
            vec!["serve", "--max-turns", "bad"],
            vec![
                "serve",
                "--data-dir",
                data_s.as_str(),
                "--keyring-file",
                kr_in_data_s.as_str(),
            ],
            vec!["serve", "--unknown-flag", "1"],
            vec!["serve", "--port"],
            vec!["preflight", "--prewarm-xrp", "10"],
            vec!["preflight", "--prewarm-xrp", "100"],
            vec!["preflight", "--prewarm-xrp", "bad"],
            vec!["preflight", "--unknown", "1"],
            vec!["status", "--unknown", "1"],
            vec![
                "cleanup",
                "--backend",
                "testnet",
                "--rpc-url",
                "http://127.0.0.1:5005",
            ],
            vec!["cleanup", "--backend", "standalone"],
            vec![
                "cleanup",
                "--backend",
                "standalone",
                "--rpc-url",
                "http://192.168.1.5:5005",
            ],
            vec!["cleanup", "--unknown", "1"],
            vec!["healthcheck", "--url", "https://example.invalid"],
            vec!["healthcheck", "--retries", "0"],
            vec!["healthcheck", "--retries", "bad"],
            vec!["healthcheck", "--retry-delay-ms", "bad"],
            vec!["healthcheck", "--timeout-secs", "0"],
            vec!["healthcheck", "--timeout-secs", "bad"],
            vec!["healthcheck", "--unknown", "1"],
        ];
        for bad in bad_cases {
            let (code, _, stderr_txt) = run_cli_capture(&bad, &empty_env);
            assert_eq!(
                code, EXIT_USER_ERROR,
                "expected EXIT_USER_ERROR for {bad:?}, stderr={stderr_txt}"
            );
        }

        // Exercise invalid STEWARD_* env var error branches cleanly
        for (env_key, bad_val) in [
            ("STEWARD_PORT", "notaport"),
            ("STEWARD_BACKEND", "mainnet"),
            ("STEWARD_TABLE_ID", "bad"),
            ("STEWARD_SEATS", "bad"),
            ("STEWARD_PRESET", "warp"),
            ("STEWARD_CLOCK_SCALE", "bad"),
            ("STEWARD_LAYOUT_SEED", "bad"),
            ("STEWARD_AUTO_PREWARM_XRP", "bad"),
            ("STEWARD_MAX_TURNS", "bad"),
        ] {
            let mut bad_env = BTreeMap::new();
            bad_env.insert("STEWARD_DATA_DIR", data_s.as_str());
            bad_env.insert("STEWARD_KEYRING_FILE", kr_s.as_str());
            bad_env.insert("STEWARD_TREASURY_FILE", tr_s.as_str());
            bad_env.insert(env_key, bad_val);
            let (code, _, _) = run_cli_capture(&["serve"], &bad_env);
            assert_eq!(
                code, EXIT_USER_ERROR,
                "expected error for {env_key}={bad_val}"
            );
        }
        // Empty env var string falls back to default cleanly
        let mut blank_env = BTreeMap::new();
        blank_env.insert("STEWARD_PORT", "   ");
        blank_env.insert("STEWARD_DATA_DIR", data_s.as_str());
        blank_env.insert("STEWARD_KEYRING_FILE", kr_s.as_str());
        blank_env.insert("STEWARD_TREASURY_FILE", tr_s.as_str());
        assert!(matches!(
            must(
                parse_cli_args(&["serve".to_owned()], |k| blank_env
                    .get(k)
                    .map(|v| (*v).to_owned())),
                "blank port env fallback"
            ),
            DaemonCommand::Serve(ServeConfig {
                port: DEFAULT_PORT,
                ..
            })
        ));
        // Relative extra_forbidden & missing keyring file error coverage
        assert!(
            validate_secret_file_path(
                "--keyring-file",
                &keyring_path,
                None,
                &[Path::new("rel_root")]
            )
            .is_ok()
        );
        assert!(
            load_steward_keyring(
                &tmp.path().join("secrets").join("missing.json"),
                &data_dir,
                TESTNET_NETWORK_ID
            )
            .is_err()
        );
        must(fs::create_dir_all(&secrets_dir), "mkdir secrets");
        let bad_json_kr = secrets_dir.join("corrupt.json");
        must(fs::write(&bad_json_kr, b"{not json"), "write corrupt kr");
        assert!(load_steward_keyring(&bad_json_kr, &data_dir, TESTNET_NETWORK_ID).is_err());

        // Preflight/status/cleanup env fallback paths
        let mut pf_env = BTreeMap::new();
        pf_env.insert("STEWARD_TREASURY_FILE", tr_s.as_str());
        pf_env.insert("STEWARD_DATA_DIR", data_s.as_str());
        pf_env.insert("STEWARD_KEYRING_FILE", kr_s.as_str());
        pf_env.insert("STEWARD_BACKEND", "testnet");
        assert!(matches!(
            must(
                parse_cli_args(&["preflight".to_owned()], |k| pf_env
                    .get(k)
                    .map(|v| (*v).to_owned())),
                "preflight env"
            ),
            DaemonCommand::Preflight(PreflightConfig {
                treasury_file: Some(_),
                prewarm_xrp: None
            })
        ));
        assert!(matches!(
            must(
                parse_cli_args(&["status".to_owned()], |k| pf_env
                    .get(k)
                    .map(|v| (*v).to_owned())),
                "status env"
            ),
            DaemonCommand::Status(_)
        ));
        assert!(matches!(
            must(
                parse_cli_args(&["cleanup".to_owned()], |k| pf_env
                    .get(k)
                    .map(|v| (*v).to_owned())),
                "cleanup env"
            ),
            DaemonCommand::Cleanup(_)
        ));

        // Valid parse for preflight, status, cleanup, healthcheck
        assert!(matches!(
            must(
                parse_cli_args(
                    &[
                        "preflight".to_owned(),
                        "--treasury-file".to_owned(),
                        tr_s.clone(),
                        "--prewarm-xrp".to_owned(),
                        "200".to_owned(),
                    ],
                    |_| None,
                ),
                "parse preflight",
            ),
            DaemonCommand::Preflight(PreflightConfig {
                treasury_file: Some(_),
                prewarm_xrp: Some(200),
            })
        ));
        assert!(matches!(
            must(
                parse_cli_args(
                    &["status".to_owned(), "--data-dir".to_owned(), data_s.clone()],
                    |_| None
                ),
                "parse status",
            ),
            DaemonCommand::Status(_)
        ));
        assert!(matches!(
            must(
                parse_cli_args(
                    &[
                        "cleanup".to_owned(),
                        "--data-dir".to_owned(),
                        data_s.clone(),
                        "--keyring-file".to_owned(),
                        kr_s.clone(),
                        "--treasury-file".to_owned(),
                        tr_s.clone(),
                        "--backend".to_owned(),
                        "standalone".to_owned(),
                        "--rpc-url".to_owned(),
                        "http://127.0.0.1:5005".to_owned(),
                    ],
                    |_| None,
                ),
                "parse cleanup",
            ),
            DaemonCommand::Cleanup(_)
        ));
        assert!(matches!(
            must(
                parse_cli_args(
                    &[
                        "healthcheck".to_owned(),
                        "--retries".to_owned(),
                        "3".to_owned(),
                        "--retry-delay-ms".to_owned(),
                        "10".to_owned(),
                        "--timeout-secs".to_owned(),
                        "2".to_owned(),
                    ],
                    |k| (k == "STEWARD_PORT").then(|| "8477".to_owned()),
                ),
                "parse healthcheck",
            ),
            DaemonCommand::Healthcheck(HealthcheckConfig {
                url,
                retries: 3,
                retry_delay_ms: 10,
                timeout_secs: 2,
            }) if url == "http://127.0.0.1:8477"
        ));
    }

    #[test]
    fn keyring_persistence_integrity_and_secret_scrubbing() {
        let tmp = TempDirGuard::new("keyring");
        let data_dir = tmp.path().join("data");
        let kr_path = tmp.path().join("secrets").join("keyring.json");

        let kr = must(
            generate_and_save_steward_keyring(
                &kr_path,
                &data_dir,
                TESTNET_NETWORK_ID,
                77,
                &[true, false, true, false],
            ),
            "generate keyring",
        );
        let loaded = must(
            load_steward_keyring(&kr_path, &data_dir, TESTNET_NETWORK_ID),
            "load keyring",
        );
        assert_eq!(
            loaded.steward_account.address(),
            kr.steward_account.address()
        );
        assert_eq!(loaded.seat_accounts.len(), 4);
        assert!(loaded.regent_accounts[0].is_some());
        assert!(loaded.regent_accounts[1].is_none());

        // Network ID mismatch must fail closed.
        assert!(load_steward_keyring(&kr_path, &data_dir, STANDALONE_NETWORK_ID).is_err());

        // Tamper checks (steward addr, seat addr, regent addr, array mismatch, regent presence mismatch)
        let orig: Value = must(
            serde_json::from_slice(&must(fs::read(&kr_path), "read kr")),
            "parse kr",
        );
        let mut bad_st = orig.clone();
        bad_st["steward_address"] = json!("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        let bad_p = tmp.path().join("secrets").join("bad.json");
        must(fs::write(&bad_p, bad_st.to_string()), "write bad_st");
        assert!(load_steward_keyring(&bad_p, &data_dir, TESTNET_NETWORK_ID).is_err());

        let mut bad_seat = orig.clone();
        bad_seat["seat_addresses"][0] = json!("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        must(fs::write(&bad_p, bad_seat.to_string()), "write bad_seat");
        assert!(load_steward_keyring(&bad_p, &data_dir, TESTNET_NETWORK_ID).is_err());

        let mut bad_reg = orig.clone();
        bad_reg["regent_addresses"][0] = json!("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        must(fs::write(&bad_p, bad_reg.to_string()), "write bad_reg");
        assert!(load_steward_keyring(&bad_p, &data_dir, TESTNET_NETWORK_ID).is_err());

        let mut bad_pres = orig.clone();
        bad_pres["regent_addresses"][1] = json!("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        must(fs::write(&bad_p, bad_pres.to_string()), "write bad_pres");
        assert!(load_steward_keyring(&bad_p, &data_dir, TESTNET_NETWORK_ID).is_err());

        let mut bad_len = orig;
        bad_len["seat_seeds"] = json!([]);
        must(fs::write(&bad_p, bad_len.to_string()), "write bad_len");
        assert!(load_steward_keyring(&bad_p, &data_dir, TESTNET_NETWORK_ID).is_err());

        // Public writer refuses seed material
        assert!(
            atomic_write_public_json_bytes(
                &data_dir.join("leak.json"),
                br#"{"seed":"sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r"}"#
            )
            .is_err()
        );
        assert!(
            atomic_write_public_json_bytes(
                &data_dir.join("leak_secp.json"),
                br#"{"seed":"sp5fghtJtpUorTwvof1NpDXAzNwf5"}"#
            )
            .is_err()
        );
        assert!(
            atomic_write_public_json_bytes(
                &data_dir.join("leak_sn.json"),
                br#"{"seed":"sn3nAkU7v8w9xPy1z2A3B4C5D6E7F"}"#
            )
            .is_err()
        );
        assert!(
            atomic_write_public_json_bytes(
                &data_dir.join("leak_bearer.json"),
                br#"{"auth":"Bearer tok_secret_leak"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn serve_standalone_real_http_lifecycle_status_healthcheck_and_wal_resume() {
        let mock_xrpl = LoopbackMockXrplServer::start();
        let tmp = TempDirGuard::new("serve_e2e");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");
        let stop_file = tmp.path().join("stop.sentinel");

        // Reserve an ephemeral free loopback port for `serve` so healthcheck knows exact URL.
        let probe_sock = must(TcpListener::bind(("127.0.0.1", 0)), "reserve port");
        let port = must(probe_sock.local_addr(), "port").port();
        drop(probe_sock);
        let base_url = format!("http://127.0.0.1:{port}");

        // Status on missing DB must fail with EXIT_RUNTIME_ERROR (2).
        let (st_missing_code, _, _) = run_cli_capture(
            &["status", "--data-dir", &data_dir.to_string_lossy()],
            &BTreeMap::new(),
        );
        assert_eq!(st_missing_code, EXIT_RUNTIME_ERROR);

        // Status on initialized but empty DB (no table_clock_state row) also fails cleanly.
        let empty_db_dir = tmp.path().join("empty_db");
        let _empty_store = must(
            StewardStore::open(empty_db_dir.join(SQLITE_FILENAME)),
            "open empty db",
        );
        assert!(
            run_status(&StatusConfig {
                data_dir: empty_db_dir
            })
            .is_err()
        );

        // 1. Fresh boot via real `execute_cli(["serve", "--backend", "standalone", ...])`
        let rpc_url_1 = mock_xrpl.url.clone();
        let data_s_1 = data_dir.to_string_lossy().into_owned();
        let kr_s_1 = keyring_file.to_string_lossy().into_owned();
        let tr_s_1 = treasury_file.to_string_lossy().into_owned();
        let stop_s_1 = stop_file.to_string_lossy().into_owned();
        let port_s = port.to_string();

        let h1 = std::thread::spawn(move || {
            let args = vec![
                "serve".to_owned(),
                "--backend".to_owned(),
                "standalone".to_owned(),
                "--rpc-url".to_owned(),
                rpc_url_1,
                "--port".to_owned(),
                port_s,
                "--table-id".to_owned(),
                "4041".to_owned(),
                "--seats".to_owned(),
                "4".to_owned(),
                "--human-seats".to_owned(),
                "0,1".to_owned(),
                "--preset".to_owned(),
                "live-club".to_owned(),
                "--data-dir".to_owned(),
                data_s_1,
                "--keyring-file".to_owned(),
                kr_s_1,
                "--treasury-file".to_owned(),
                tr_s_1,
                "--stop-file".to_owned(),
                stop_s_1,
            ];
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(&args, |_| None, &mut out, &mut err);
            (
                code,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        });

        // Wait for live `healthcheck` via real CLI (generous 30s budget for instrumented CI runners).
        let (hc_code, hc_out, hc_err) = run_cli_capture(
            &[
                "healthcheck",
                "--url",
                &base_url,
                "--retries",
                "300",
                "--retry-delay-ms",
                "100",
            ],
            &BTreeMap::new(),
        );
        if hc_code != EXIT_OK {
            let _ = fs::write(&stop_file, b"abort\n");
            let serve1_res = h1.join();
            panic!("healthcheck failed (code={hc_code}): {hc_err}; serve1={serve1_res:?}");
        }
        let health1: TableHealthStatus = must(serde_json::from_str(&hc_out), "parse health1");
        assert_eq!(health1.status, "ok");
        assert_eq!(health1.table_id, 4041);
        assert_eq!(health1.network_id, STANDALONE_NETWORK_ID);
        assert_eq!(health1.turn, 1);
        assert_eq!(health1.phase, "TalkAndMarket");
        assert!(!health1.completed);
        assert_eq!(health1.seats_joined, 0);
        assert_eq!(health1.seat_count, 4);

        // Join Seat 0 over HTTP so SQLite WAL records registered key + deadlines!
        let cli = must(
            GameTableLoopbackClient::connect_loopback(&base_url),
            "connect loopback client",
        );
        let mut ks0 = must(LocalKeyStore::open(&tmp.path().join("ks0")), "open ks0");
        let _ = must(
            cli.join_seat(&mut ks0, TableId(4041), 0, SeatIdentity::Human),
            "join seat 0",
        );

        // Query `league-steward status --data-dir <dir>` while running
        let (st_code, st_out, st_err) = run_cli_capture(
            &["status", "--data-dir", &data_dir.to_string_lossy()],
            &BTreeMap::new(),
        );
        assert_eq!(st_code, EXIT_OK, "status stderr: {st_err}");
        let status1: DaemonStatusReport = must(serde_json::from_str(&st_out), "parse status1");
        assert_eq!(status1.table_id, 4041);
        assert_eq!(status1.turn, 1);
        assert_eq!(status1.phase, "TalkAndMarket");
        assert_eq!(status1.seats_registered, 1);
        assert_eq!(status1.seat_count, 4);
        assert_eq!(status1.bundles_for_turn, 0);
        assert_eq!(status1.tx_intents_for_turn, 0);
        assert!(!st_out.contains("sEd"));

        // Trigger clean shutdown via `--stop-file`
        must(fs::write(&stop_file, b"drain\n"), "write stop file");
        let (code1, out1, err1) = h1.join().unwrap_or_else(|_| panic!("serve1 thread"));
        assert_eq!(code1, EXIT_OK, "serve1 stderr: {err1}");
        assert!(out1.contains("\"event\":\"table_ready\""));
        assert!(out1.contains("\"resumed\":false"));
        assert!(out1.contains("\"event\":\"shutdown\""));
        assert!(!out1.contains("sEd"));

        // Verify zero seeds in data_dir public files
        for fname in [ARCHIVIST_FILENAME, RESERVE_POOL_FILENAME, META_FILENAME] {
            let txt = must(fs::read_to_string(data_dir.join(fname)), fname);
            assert!(!txt.contains("sEd"), "seed leaked into {fname}");
        }

        // 2. Restart `serve` against the same data_dir + keyring_file and prove WAL resume with ZERO timer reset!
        must(fs::remove_file(&stop_file), "remove stop file");
        let rpc_url_2 = mock_xrpl.url.clone();
        let data_s_2 = data_dir.to_string_lossy().into_owned();
        let kr_s_2 = keyring_file.to_string_lossy().into_owned();
        let tr_s_2 = treasury_file.to_string_lossy().into_owned();
        let stop_s_2 = stop_file.to_string_lossy().into_owned();
        let port_s_2 = port.to_string();

        let h2 = std::thread::spawn(move || {
            let args = vec![
                "serve".to_owned(),
                "--backend".to_owned(),
                "standalone".to_owned(),
                "--rpc-url".to_owned(),
                rpc_url_2,
                "--port".to_owned(),
                port_s_2,
                "--table-id".to_owned(),
                "4041".to_owned(),
                "--seats".to_owned(),
                "4".to_owned(),
                "--human-seats".to_owned(),
                "0,1".to_owned(),
                "--preset".to_owned(),
                "live-club".to_owned(),
                "--data-dir".to_owned(),
                data_s_2,
                "--keyring-file".to_owned(),
                kr_s_2,
                "--treasury-file".to_owned(),
                tr_s_2,
                "--stop-file".to_owned(),
                stop_s_2,
            ];
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(&args, |_| None, &mut out, &mut err);
            (
                code,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        });

        let (hc2_code, hc2_out, hc2_err) = run_cli_capture(
            &[
                "healthcheck",
                "--url",
                &base_url,
                "--retries",
                "300",
                "--retry-delay-ms",
                "100",
            ],
            &BTreeMap::new(),
        );
        if hc2_code != EXIT_OK {
            let _ = fs::write(&stop_file, b"abort\n");
            let serve2_res = h2.join();
            panic!("healthcheck2 failed (code={hc2_code}): {hc2_err}; serve2={serve2_res:?}");
        }
        let health2: TableHealthStatus = must(serde_json::from_str(&hc2_out), "parse health2");
        assert_eq!(health2.seats_joined, 1);
        assert_eq!(health2.turn, 1);

        let (st2_code, st2_out, _) = run_cli_capture(
            &["status", "--data-dir", &data_dir.to_string_lossy()],
            &BTreeMap::new(),
        );
        assert_eq!(st2_code, EXIT_OK);
        let status2: DaemonStatusReport = must(serde_json::from_str(&st2_out), "parse status2");
        assert_eq!(status2.t_cancel_lock_unix, status1.t_cancel_lock_unix);
        assert_eq!(status2.t_commit_close_unix, status1.t_commit_close_unix);
        assert_eq!(status2.seats_registered, 1);

        must(fs::write(&stop_file, b"drain\n"), "write stop2");
        let (code2, out2, err2) = h2.join().unwrap_or_else(|_| panic!("serve2 thread"));
        assert_eq!(code2, EXIT_OK, "serve2 stderr: {err2}");
        assert!(out2.contains("\"resumed\":true"));
        assert!(out2.contains("\"phoenix_rehydrated\":false"));

        // 3. Healthcheck against stopped port returns EXIT_RUNTIME_ERROR (2)
        let (hc_down, _, _) = run_cli_capture(
            &[
                "healthcheck",
                "--url",
                &base_url,
                "--retries",
                "2",
                "--retry-delay-ms",
                "5",
                "--timeout-secs",
                "1",
            ],
            &BTreeMap::new(),
        );
        assert_eq!(hc_down, EXIT_RUNTIME_ERROR);

        // 4. Healthcheck against a server returning HTTP 503 or non-ok status fails cleanly
        for bad_resp in [
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"status\":123}",
            "HTTP/1.1 200 OK\r\nContent-Length: 120\r\nConnection: close\r\n\r\n{\"status\":\"degraded\",\"network_id\":1,\"table_id\":1,\"turn\":1,\"phase\":\"TalkAndMarket\",\"completed\":false,\"seats_joined\":0,\"seat_count\":4}",
        ] {
            let l = must(TcpListener::bind(("127.0.0.1", 0)), "bind bad healthz");
            let p = must(l.local_addr(), "bad healthz addr").port();
            let resp_owned = bad_resp.to_owned();
            let th = std::thread::spawn(move || {
                if let Ok((mut s, _)) = l.accept() {
                    let mut buf = [0u8; 256];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(resp_owned.as_bytes());
                }
            });
            let bad_cfg = HealthcheckConfig {
                url: format!("http://127.0.0.1:{p}"),
                retries: 1,
                retry_delay_ms: 0,
                timeout_secs: 2,
            };
            assert!(run_healthcheck(&bad_cfg).is_err());
            let _ = th.join();
        }

        // 5. Cleanup via real standalone CLI entrypoint!
        let (cl_code, cl_out, cl_err) = run_cli_capture(
            &[
                "cleanup",
                "--data-dir",
                &data_dir.to_string_lossy(),
                "--keyring-file",
                &keyring_file.to_string_lossy(),
                "--treasury-file",
                &treasury_file.to_string_lossy(),
                "--backend",
                "standalone",
                "--rpc-url",
                &mock_xrpl.url,
            ],
            &BTreeMap::new(),
        );
        assert_eq!(cl_code, EXIT_OK, "cleanup stderr: {cl_err}");
        let cl_rep: DaemonCleanupReport = must(serde_json::from_str(&cl_out), "parse cleanup");
        assert_eq!(cl_rep.cleanup.account_deletes_submitted, 0);
        assert_eq!(cl_rep.treasury_address, GENESIS_ACCOUNT_ADDRESS);
    }

    #[test]
    fn serve_resume_auto_phoenix_rehydrates_on_wipe_and_guards_incomplete_state() {
        let tmp = TempDirGuard::new("phoenix_serve");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        // Anchor initial close_time so after bootstrap + 4 joins (~60-75 RPC probes at +4s each)
        // `handle_join`'s synced LiveClub (600s) Turn 1 close lands cleanly inside vendored
        // `drand quicknet` rounds 1..=160 (`DRAND_QUICKNET_GENESIS_UNIX + 0..=477`).
        let turn1_round1000_open_ripple =
            (DRAND_QUICKNET_GENESIS_UNIX + 12 - 600) - XRPL_RIPPLE_EPOCH_UNIX;
        node.set_close_time(turn1_round1000_open_ripple);
        let testnet = must(
            Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let probe_sock = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe_sock.local_addr(), "port").port();
        drop(probe_sock);

        // Fresh boot on mock Testnet, join all 4 seats, settle Turn 1, exit cleanly on max_turns=1.
        let cfg_turn1 = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4045,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 17,
            data_dir: data_dir.clone(),
            keyring_file: keyring_file.clone(),
            treasury_file: treasury_file.clone(),
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };

        let base_url = format!("http://127.0.0.1:{port}");
        let client_dir = tmp.path().join("clients");
        let turn1_stop = Arc::new(AtomicBool::new(false));
        let turn1_stop_bg = Arc::clone(&turn1_stop);
        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(turn1_stop_bg);
            // Wait for healthz (generous 30s budget for instrumented CI runners)
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&base_url),
                "connect driver",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4045), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                must(
                    cli.submit_turn_bundle(
                        &mut ks,
                        TableId(4045),
                        1,
                        s,
                        SealedOrderBundle::default(),
                    ),
                    "submit turn 1",
                );
            }
        });

        let mut out1 = Vec::new();
        let sum1 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg_turn1,
                vendored_exact_quicknet_sig,
                Some(&turn1_stop),
                &mut out1,
            ),
            "serve fresh testnet",
        );
        must(
            driver.join().map_err(|_| "driver thread panicked"),
            "driver thread join",
        );
        assert!(!sum1.resumed);
        assert!(!sum1.phoenix_rehydrated);
        assert_eq!(sum1.final_turn, 2);
        let out1_txt = String::from_utf8_lossy(&out1);
        assert!(out1_txt.contains("\"event\":\"turn_settled\""));

        let st_pre_wipe = must(
            run_status(&StatusConfig {
                data_dir: data_dir.clone(),
            }),
            "status pre wipe",
        );
        assert_eq!(st_pre_wipe.turn, 2);

        // Simulate public XRPL Testnet reset!
        node.wipe_to_fresh_testnet(treasury.address());

        // Resume after wipe -> must automatically run reconcile_on_startup -> 3-wave Phoenix!
        let stop_flag = AtomicBool::new(true);
        let cfg_resume = ServeConfig {
            port: 0,
            max_turns: None,
            ..cfg_turn1.clone()
        };
        let mut out2 = Vec::new();
        let sum2 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg_resume,
                vendored_exact_quicknet_sig,
                Some(&stop_flag),
                &mut out2,
            ),
            "serve resume phoenix",
        );
        assert!(sum2.resumed);
        assert!(sum2.phoenix_rehydrated);
        assert_eq!(sum2.final_turn, 2);
        assert_eq!(sum2.seats_joined, 4);
        let out2_txt = String::from_utf8_lossy(&out2);
        assert!(out2_txt.contains("\"event\":\"phoenix_rehydrated\""));

        // Verify turn deadlines survived Phoenix without resetting!
        let st_post_wipe = must(
            run_status(&StatusConfig {
                data_dir: data_dir.clone(),
            }),
            "status post wipe",
        );
        assert_eq!(st_post_wipe.turn, 2);
        assert_eq!(
            st_post_wipe.t_cancel_lock_unix,
            st_pre_wipe.t_cancel_lock_unix
        );
        assert_eq!(
            st_post_wipe.t_commit_close_unix,
            st_pre_wipe.t_commit_close_unix
        );

        // Resume also succeeds when optional reserve-pool.json and meta.json are absent!
        let _ = fs::remove_file(data_dir.join(RESERVE_POOL_FILENAME));
        let _ = fs::remove_file(data_dir.join(META_FILENAME));
        let mut out_no_meta = Vec::new();
        let sum_no_meta = must(
            run_serve_with_client(
                &ledger_client,
                &cfg_resume,
                vendored_exact_quicknet_sig,
                Some(&stop_flag),
                &mut out_no_meta,
            ),
            "serve resume without reserve/meta files",
        );
        assert!(sum_no_meta.resumed);
        assert!(!sum_no_meta.phoenix_rehydrated);

        // Fresh bootstrap reusing an ALREADY-EXISTING keyring.json on a clean ledger (Season 2 recycling!).
        let s2_node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        let s2_testnet = must(
            Testnet::with_transport(s2_node, "https://s.altnet", "https://faucet"),
            "s2 testnet",
        );
        let s2_client = TestnetLedgerClient::with_config(
            &s2_testnet,
            must(treasury.clone_ed25519(), "clone tr s2"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );
        let s2_dir = tmp.path().join("season2_data");
        let s2_cfg = ServeConfig {
            data_dir: s2_dir,
            table_id: 4049,
            ..cfg_resume.clone()
        };
        let mut out_s2 = Vec::new();
        let sum_s2 = must(
            run_serve_with_client(
                &s2_client,
                &s2_cfg,
                vendored_exact_quicknet_sig,
                Some(&stop_flag),
                &mut out_s2,
            ),
            "fresh bootstrap reusing existing keyring",
        );
        assert!(!sum_s2.resumed);
        assert_eq!(sum_s2.table_id, 4049);

        // Fail-closed: interrupted mid-settlement tx intent (`NeedsAction`) blocks silent resume.
        let store = must(
            StewardStore::open(data_dir.join(SQLITE_FILENAME)),
            "open db",
        );
        let clock = must(store.load_table_clock_state(), "load clock")
            .unwrap_or_else(|| panic!("missing clock"));
        must(
            store.upsert_tx_intent(&XrplTxIntentRow {
                turn: clock.turn,
                step_idx: 0,
                tx_kind: "Batch".to_owned(),
                tickets: TxIntentTickets::default(),
                precomputed_outer_hash: "AA".repeat(32),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec!["AA".repeat(32)],
                reverted_outer_hashes: Vec::new(),
                signed_blob: "DEADBEEF".to_owned(),
                submitted_at_ledger_a: 1,
                last_ledger_seq: 999_999,
                fee_drops: 100,
                status: TxIntentStatus::Submitted,
            }),
            "insert pending intent",
        );
        drop(store);
        let mut out_blocked = Vec::new();
        let blocked_err = run_serve_with_client(
            &ledger_client,
            &cfg_resume,
            vendored_exact_quicknet_sig,
            Some(&stop_flag),
            &mut out_blocked,
        )
        .err()
        .unwrap_or_else(|| panic!("expected NeedsAction block"));
        assert_eq!(blocked_err.code(), "STEWARD_PROTOCOL");
        let blocked_se = blocked_err.to_structured_error();
        assert!(blocked_se.hint.contains("league-steward status --data-dir"));
        assert!(
            blocked_err.to_string().contains("999999")
                && blocked_err
                    .to_string()
                    .contains("league-steward status --data-dir"),
            "unexpected NeedsAction error: {blocked_err}"
        );

        // Fail-closed: RejectedPermanent step blocks resume.
        let store2 = must(
            StewardStore::open(data_dir.join(SQLITE_FILENAME)),
            "open db2",
        );
        must(
            store2.upsert_tx_intent(&XrplTxIntentRow {
                turn: clock.turn,
                step_idx: 0,
                tx_kind: "Batch".to_owned(),
                tickets: TxIntentTickets::default(),
                precomputed_outer_hash: "BB".repeat(32),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec!["BB".repeat(32)],
                reverted_outer_hashes: Vec::new(),
                signed_blob: "DEADBEEF".to_owned(),
                submitted_at_ledger_a: 1,
                last_ledger_seq: 999_999,
                fee_drops: 100,
                status: TxIntentStatus::RejectedPermanent,
            }),
            "insert rejected intent",
        );
        drop(store2);
        let rejected_err = run_serve_with_client(
            &ledger_client,
            &cfg_resume,
            vendored_exact_quicknet_sig,
            Some(&stop_flag),
            &mut out_blocked,
        )
        .err()
        .unwrap_or_else(|| panic!("expected StepRejectedPermanent block"));
        assert_eq!(rejected_err.code(), "STEWARD_PROTOCOL");
        assert!(rejected_err.to_string().contains(&"BB".repeat(32)));
        assert!(
            rejected_err
                .to_string()
                .contains("league-steward status --data-dir")
        );

        // Fail-closed: partial persisted state (sqlite exists, archivist missing) refuses to overwrite.
        let partial_dir = tmp.path().join("partial");
        must(fs::create_dir_all(&partial_dir), "mkdir partial");
        let p_store = must(
            StewardStore::open(partial_dir.join(SQLITE_FILENAME)),
            "p db",
        );
        must(
            p_store.save_table_clock_state(&TableClockStateRow {
                table_id: TableId(4046),
                turn: 1,
                phase: TableClockPhase::TalkAndMarket,
                open_ledger_index: 10,
                open_close_time_unix: 1_760_000_000,
                t_cancel_lock_unix: 1_760_000_150,
                t_commit_close_unix: 1_760_000_600,
                effective_t_commit_close_unix: None,
                next_whisper_tick: 1,
                last_validated_ledger_index: 10,
                last_validated_ledger_hash: String::new(),
            }),
            "save partial clock",
        );
        drop(p_store);
        let partial_cfg = ServeConfig {
            data_dir: partial_dir,
            ..cfg_resume.clone()
        };
        let partial_err = run_serve_with_client(
            &ledger_client,
            &partial_cfg,
            vendored_exact_quicknet_sig,
            Some(&stop_flag),
            &mut out_blocked,
        )
        .err()
        .unwrap_or_else(|| panic!("expected incomplete persisted state refusal"));
        assert_eq!(partial_err.code(), "STEWARD_STORAGE");
        assert!(
            partial_err
                .to_string()
                .contains(&partial_cfg.keyring_file.display().to_string())
        );

        // Fail-closed: backend network_id mismatch
        let wrong_net_cfg = ServeConfig {
            backend: DaemonBackend::Standalone,
            rpc_url: Some("http://127.0.0.1:5005/".to_owned()),
            ..cfg_resume
        };
        assert!(
            run_serve_with_client(
                &ledger_client,
                &wrong_net_cfg,
                vendored_exact_quicknet_sig,
                Some(&stop_flag),
                &mut out_blocked,
            )
            .is_err()
        );
    }

    #[test]
    fn preflight_and_cleanup_offline_mock_coverage() {
        struct MockPreflightRpc {
            balances: RefCell<BTreeMap<String, u64>>,
            steward_addr: String,
            seat0_addr: String,
            regent0_addr: String,
        }

        impl Transport for MockPreflightRpc {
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
                match method {
                    "server_info" => Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": 1,
                                "complete_ledgers": "1-999999",
                                "validated_ledger": { "seq": 50_000 }
                            }
                        }
                    })),
                    "feature" => {
                        let mut features = serde_json::Map::new();
                        for (idx, name) in TESTNET_REQUIRED_AMENDMENTS.iter().enumerate() {
                            features.insert(
                                format!("{idx:064X}"),
                                json!({ "name": name, "enabled": true, "supported": true }),
                            );
                        }
                        Ok(json!({ "result": { "features": features } }))
                    }
                    "fee" => Ok(json!({
                        "result": {
                            "drops": { "base_fee": "10", "open_ledger_fee": "10", "minimum_fee": "10" },
                            "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                        }
                    })),
                    "ledger" => Ok(json!({
                        "result": {
                            "ledger": { "ledger_index": 50_000, "close_time": 800_000_500 }
                        }
                    })),
                    "account_info" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        if let Some(&bal) = self.balances.borrow().get(acct) {
                            Ok(json!({
                                "result": {
                                    "account_data": {
                                        "Sequence": 5,
                                        "Balance": bal.to_string(),
                                        "OwnerCount": 1
                                    }
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "error": "actNotFound" } }))
                        }
                    }
                    "account_objects" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        if acct == self.steward_addr {
                            Ok(json!({
                                "result": {
                                    "account_objects": [
                                        {
                                            "LedgerEntryType": "Credential",
                                            "Issuer": self.steward_addr,
                                            "Subject": self.seat0_addr,
                                            "CredentialType": hex::encode_upper(b"SEAT_HUMAN")
                                        },
                                        {
                                            "LedgerEntryType": "Oracle",
                                            "Owner": self.steward_addr,
                                            "OracleDocumentID": 1
                                        },
                                        {
                                            "LedgerEntryType": "PermissionedDomain",
                                            "Owner": self.steward_addr,
                                            "index": "DD".repeat(32)
                                        }
                                    ]
                                }
                            }))
                        } else if acct == self.seat0_addr {
                            Ok(json!({
                                "result": {
                                    "account_objects": [
                                        {
                                            "LedgerEntryType": "Escrow",
                                            "Account": self.seat0_addr,
                                            "CancelAfter": 800_000_100,
                                            "PreviousTxnID": "11".repeat(32)
                                        },
                                        {
                                            "LedgerEntryType": "Escrow",
                                            "Account": self.seat0_addr,
                                            "CancelAfter": 800_000_900,
                                            "PreviousTxnID": "22".repeat(32)
                                        },
                                        {
                                            "LedgerEntryType": "Check",
                                            "Account": self.seat0_addr,
                                            "Destination": self.regent0_addr,
                                            "index": "CC".repeat(32)
                                        }
                                    ]
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "account_objects": [] } }))
                        }
                    }
                    "account_lines" => Ok(json!({
                        "result": {
                            "lines": [
                                {
                                    "account": self.steward_addr,
                                    "currency": "MKT",
                                    "balance": "12.5",
                                    "limit": "1000000"
                                }
                            ]
                        }
                    })),
                    "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    "tx" => {
                        let hash = params["transaction"].as_str().unwrap_or_default();
                        if hash == "11".repeat(32) {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 49_999,
                                    "tx_json": { "Sequence": 0, "TicketSequence": 77 },
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        } else {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 50_001,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        }
                    }
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }

        struct MockDrand(RefCell<VecDeque<Result<DrandHttpResponse, String>>>);
        impl DrandHttpTransport for MockDrand {
            fn get(&self, _url: &str, _timeout: Duration) -> Result<DrandHttpResponse, String> {
                self.0
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| Err("no mock response".to_owned()))
            }
        }

        struct MockFaucet {
            seed: String,
            addr: String,
        }
        impl FaucetTransport for MockFaucet {
            fn post_faucet(&self, _url: &str) -> Result<FaucetHttpResponse, String> {
                Ok(FaucetHttpResponse {
                    status: 200,
                    retry_after_secs: None,
                    body_json: Some(json!({
                        "seed": self.seed,
                        "account": { "classicAddress": self.addr }
                    })),
                    body_text: "{}".to_owned(),
                })
            }
        }

        let steward = must(StandAloneAccount::generate_ed25519(), "st");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "s0");
        let regent0 = must(StandAloneAccount::generate_ed25519(), "r0");
        let tr_wallet = must(Wallet::create(Some(CryptoAlgorithm::ED25519)), "tr wallet");
        let tr_addr = tr_wallet.classic_address.clone();
        let tr_seed = tr_wallet.seed.clone();

        let mut balances = BTreeMap::new();
        balances.insert(steward.address().to_owned(), 40 * DROPS_PER_XRP);
        balances.insert(seat0.address().to_owned(), 20 * DROPS_PER_XRP);
        balances.insert(regent0.address().to_owned(), 5 * DROPS_PER_XRP);
        balances.insert(tr_addr.clone(), 450 * DROPS_PER_XRP);

        let rpc = MockPreflightRpc {
            balances: RefCell::new(balances),
            steward_addr: steward.address().to_owned(),
            seat0_addr: seat0.address().to_owned(),
            regent0_addr: regent0.address().to_owned(),
        };
        let testnet = must(
            Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let relays = default_drand_quicknet_relays();
        let drand_mixed = MockDrand(RefCell::new(VecDeque::from([
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
            }),
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": "00".repeat(32) }).to_string(),
            }),
            Ok(DrandHttpResponse {
                status: 503,
                body: "busy".to_owned(),
            }),
            Err("connection reset".to_owned()),
        ])));
        let faucet = MockFaucet {
            seed: tr_seed,
            addr: tr_addr.clone(),
        };

        let tmp = TempDirGuard::new("preflight");
        let tf_path = tmp.path().join("secrets").join("treasury.json");

        // 1. Preflight with prewarm_xrp=100 succeeds, verifies 8 amendments + mixed drand relays, saves treasury.
        let rep1 = must(
            run_preflight_with_clients(
                &testnet,
                &relays,
                &drand_mixed,
                &faucet,
                &PreflightConfig {
                    treasury_file: Some(tf_path.clone()),
                    prewarm_xrp: Some(100),
                },
                &[],
            ),
            "preflight prewarm",
        );
        assert_eq!(rep1.status, "ok");
        assert_eq!(rep1.network_id, TESTNET_NETWORK_ID);
        assert_eq!(
            rep1.amendments_enabled.len(),
            TESTNET_REQUIRED_AMENDMENTS.len()
        );
        assert_eq!(rep1.drand_relays_ok, 1);
        assert!(rep1.treasury.is_some());
        let rep1_json = must(serde_json::to_string(&rep1), "ser rep1");
        assert!(!rep1_json.contains("sEd"));

        // 2. Preflight with existing treasury file (no prewarm) queries live balance.
        let drand_ok = MockDrand(RefCell::new(VecDeque::from([
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
            }),
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
            }),
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
            }),
            Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
            }),
        ])));
        let rep2 = must(
            run_preflight_with_clients(
                &testnet,
                &relays,
                &drand_ok,
                &faucet,
                &PreflightConfig {
                    treasury_file: Some(tf_path.clone()),
                    prewarm_xrp: None,
                },
                &[],
            ),
            "preflight balance only",
        );
        assert_eq!(rep2.drand_relays_ok, 4);
        assert_eq!(
            rep2.treasury.as_ref().map(|t| t.balance_drops),
            Some(450 * DROPS_PER_XRP)
        );

        // 2b. Test resolve_testnet_treasury_account (prewarm > 0, reuse with 0, missing with 0).
        let resolve_data = tmp.path().join("resolve_data");
        let resolve_cfg_prewarm = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 1,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            layout_seed: 1,
            data_dir: resolve_data.clone(),
            keyring_file: tmp.path().join("secrets").join("kr_res.json"),
            treasury_file: tf_path.clone(),
            auto_prewarm_xrp: 100,
            max_turns: None,
            stop_file: None,
        };
        let acc_prewarm = must(
            resolve_testnet_treasury_account(&testnet, &faucet, &resolve_cfg_prewarm),
            "resolve prewarm existing",
        );
        assert_eq!(acc_prewarm.address(), tr_addr);
        // Also cover creating a brand-new treasury file when none existed yet (`!report.reused_existing_treasury`).
        let fresh_tf = tmp
            .path()
            .join("secrets")
            .join("fresh_resolve_treasury.json");
        let resolve_cfg_fresh = ServeConfig {
            treasury_file: fresh_tf.clone(),
            auto_prewarm_xrp: 100,
            ..resolve_cfg_prewarm.clone()
        };
        let acc_fresh = must(
            resolve_testnet_treasury_account(&testnet, &faucet, &resolve_cfg_fresh),
            "resolve prewarm fresh",
        );
        assert_eq!(acc_fresh.address(), tr_addr);
        assert!(fresh_tf.is_file());
        let resolve_cfg_reuse = ServeConfig {
            auto_prewarm_xrp: 0,
            ..resolve_cfg_prewarm.clone()
        };
        let acc_reuse = must(
            resolve_testnet_treasury_account(&testnet, &faucet, &resolve_cfg_reuse),
            "resolve reuse",
        );
        assert_eq!(acc_reuse.address(), tr_addr);
        let resolve_cfg_missing = ServeConfig {
            treasury_file: tmp.path().join("secrets").join("no_such_treasury.json"),
            auto_prewarm_xrp: 0,
            ..resolve_cfg_prewarm
        };
        assert!(resolve_testnet_treasury_account(&testnet, &faucet, &resolve_cfg_missing).is_err());

        // 2c. Unfunded treasury (`actNotFound`) returns 0 balance cleanly in preflight!
        let ghost_wallet = must(Wallet::create(Some(CryptoAlgorithm::ED25519)), "ghost");
        let ghost_tf = tmp.path().join("secrets").join("ghost_treasury.json");
        let ghost_key = must(
            crate::ledger_client::TestnetTreasuryKey::from_ed25519_seed(&ghost_wallet.seed),
            "ghost key",
        );
        must(
            save_ephemeral_treasury(&ghost_tf, &[], &ghost_key),
            "save ghost",
        );
        let drand_one = MockDrand(RefCell::new(VecDeque::from([Ok(DrandHttpResponse {
            status: 200,
            body: json!({ "hash": DRAND_QUICKNET_CHAIN_HASH_HEX }).to_string(),
        })])));
        let rep_ghost = must(
            run_preflight_with_clients(
                &testnet,
                &relays[..1],
                &drand_one,
                &faucet,
                &PreflightConfig {
                    treasury_file: Some(ghost_tf),
                    prewarm_xrp: None,
                },
                &[],
            ),
            "preflight unfunded treasury",
        );
        assert_eq!(
            rep_ghost.treasury.as_ref().map(|t| t.balance_drops),
            Some(0)
        );

        // 3. Zero reachable drand relays -> DrandRelayFailed with per-relay probe summaries
        let drand_dead = MockDrand(RefCell::new(VecDeque::new()));
        let drand_err = run_preflight_with_clients(
            &testnet,
            &relays,
            &drand_dead,
            &faucet,
            &PreflightConfig {
                treasury_file: None,
                prewarm_xrp: None,
            },
            &[],
        )
        .err()
        .unwrap_or_else(|| panic!("expected DrandRelayFailed"));
        assert!(
            matches!(drand_err, StewardError::DrandRelayFailed(ref msg) if msg.contains(&relays[0].base_url)),
            "expected per-relay probe summary in DrandRelayFailed, got {drand_err}"
        );

        // 4. Full 3-wave cleanup with expired escrow, seat-signed check, creds, oracle, domain, delegation, IOU clawback & Steward sweep!
        let keyring = StewardKeyRing {
            steward_account: steward,
            seat_accounts: vec![seat0],
            regent_accounts: vec![Some(regent0)],
        };
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 4,
            ..SubmitPolicy::default()
        });
        let cl = must(
            run_cleanup_with_client(&testnet, &submitter, &keyring, &tr_addr),
            "run_cleanup_with_client",
        );
        assert_eq!(cl.cleanup.account_deletes_submitted, 0);
        assert_eq!(cl.cleanup.escrows_canceled, 1); // unexpired 2nd escrow skipped!
        assert_eq!(cl.cleanup.checks_canceled, 1);
        assert_eq!(cl.cleanup.credentials_deleted, 1);
        assert_eq!(cl.cleanup.oracles_deleted, 1);
        assert_eq!(cl.cleanup.domains_deleted, 1);
        assert_eq!(cl.cleanup.delegations_cleared, 1);
        assert_eq!(cl.cleanup.trustlines_zeroed, 1);
        assert!(cl.steward_xrp_swept_drops > 0);
        assert_eq!(
            cl.total_xrp_swept_drops,
            cl.cleanup.xrp_swept_drops + cl.steward_xrp_swept_drops
        );
        // Self-treasury sweep on steward returns 0 cleanly
        assert_eq!(
            must(
                sweep_steward_excess_xrp(
                    &testnet,
                    &submitter,
                    &keyring.steward_account,
                    keyring.steward_account.address(),
                    &ReserveParams::default(),
                    DEFAULT_RECYCLE_BUFFER_DROPS
                ),
                "self treasury sweep"
            ),
            0
        );
    }

    #[test]
    fn vps_deployment_pack_enforces_hardening_and_zero_secret_invariants() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| panic!("resolve repo root"));
        let vps_dir = repo_root.join("deploy").join("vps");
        let doc_path = repo_root.join("docs").join("vps-deployment.md");

        let read_utf8 = |p: &Path| {
            assert!(
                p.is_file(),
                "missing required deployment file {}",
                p.display()
            );
            must(fs::read_to_string(p), &p.display().to_string())
        };

        let caddyfile = read_utf8(&vps_dir.join("Caddyfile"));
        for needle in [
            "{$STEWARD_DOMAIN}",
            "127.0.0.1:{$STEWARD_PORT:8470}",
            "max_size 64KB",
            "read_timeout 180s",
            "write_timeout 30s",
            "dial_timeout 5s",
            "health_uri /v1/healthz",
            "health_interval 15s",
            "X-Game-Signature",
            "Strict-Transport-Security",
            "X-Content-Type-Options",
            "Referrer-Policy",
            "tls1.2 tls1.3",
        ] {
            assert!(
                caddyfile.contains(needle),
                "Caddyfile missing required directive `{needle}`"
            );
        }

        let service = read_utf8(&vps_dir.join("league-steward.service"));
        for needle in [
            "User=merchant-league",
            "Group=merchant-league",
            "EnvironmentFile=/etc/merchant-league/league-steward.env",
            "WorkingDirectory=/var/lib/merchant-league",
            "StartLimitIntervalSec=120s",
            "StartLimitBurst=5",
            "ExecStartPre=/bin/rm -f /var/lib/merchant-league/.shutdown-requested",
            "ExecStart=/usr/local/bin/league-steward serve --stop-file /var/lib/merchant-league/.shutdown-requested",
            "ExecStartPost=/usr/local/bin/league-steward healthcheck --url http://${STEWARD_BIND_HOST}:${STEWARD_PORT} --retries 240 --retry-delay-ms 1000",
            "ExecStop=/bin/sh -c 'touch /var/lib/merchant-league/.shutdown-requested",
            "ExecStopPost=/bin/rm -f /var/lib/merchant-league/.shutdown-requested",
            "TimeoutStartSec=300s",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectControlGroups=yes",
            "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
            "RestrictNamespaces=yes",
            "LockPersonality=yes",
            "MemoryDenyWriteExecute=yes",
            "SystemCallFilter=@system-service",
            "ReadWritePaths=/var/lib/merchant-league",
            "ReadOnlyPaths=/etc/merchant-league",
        ] {
            assert!(
                service.contains(needle),
                "league-steward.service missing hardening directive `{needle}`"
            );
        }

        let env_example = read_utf8(&vps_dir.join("league-steward.env.example"));
        for needle in [
            "STEWARD_DOMAIN=table.example.invalid",
            "STEWARD_PORT=8470",
            "STEWARD_BACKEND=testnet",
            "STEWARD_DATA_DIR=/var/lib/merchant-league",
            "STEWARD_KEYRING_FILE=/etc/merchant-league/keyring.json",
            "STEWARD_TREASURY_FILE=/etc/merchant-league/treasury.json",
            "STEWARD_AUTO_PREWARM_XRP=400",
        ] {
            assert!(
                env_example.contains(needle),
                "league-steward.env.example missing `{needle}`"
            );
        }

        let provision = read_utf8(&vps_dir.join("provision-ubuntu.sh"));
        assert!(
            !provision.contains('\r'),
            "provision-ubuntu.sh must use LF endings"
        );
        for needle in [
            "set -euo pipefail",
            "merchant-league",
            "0750",
            "0700",
            "systemd-timesyncd",
            "ufw allow 22/tcp",
            "ufw allow 80/tcp",
            "ufw allow 443/tcp",
            "ufw deny \"${EFFECTIVE_STEWARD_PORT}/tcp\"",
            "caddy validate --config /etc/caddy/Caddyfile",
        ] {
            assert!(
                provision.contains(needle),
                "provision-ubuntu.sh missing `{needle}`"
            );
        }

        let backup_sh = read_utf8(&vps_dir.join("backup-wal.sh"));
        assert!(
            !backup_sh.contains('\r'),
            "backup-wal.sh must use LF endings"
        );
        for needle in [
            "set -euo pipefail",
            "sqlite3",
            ".backup",
            "archivist.json",
            "PRAGMA integrity_check;",
            "/etc/merchant-league",
            "14",
        ] {
            assert!(
                backup_sh.contains(needle),
                "backup-wal.sh missing `{needle}`"
            );
        }

        let backup_svc = read_utf8(&vps_dir.join("league-steward-backup.service"));
        for needle in [
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "InaccessiblePaths=/etc/merchant-league",
            "ReadWritePaths=/var/lib/merchant-league /var/backups/merchant-league",
        ] {
            assert!(
                backup_svc.contains(needle),
                "league-steward-backup.service missing `{needle}`"
            );
        }

        let backup_timer = read_utf8(&vps_dir.join("league-steward-backup.timer"));
        assert!(backup_timer.contains("OnCalendar=hourly"));
        assert!(backup_timer.contains("Unit=league-steward-backup.service"));

        let doc = read_utf8(&doc_path);
        for needle in [
            "provision-ubuntu.sh",
            "league-steward preflight",
            "league-steward status",
            "league-steward cleanup",
            "/v1/healthz",
            "league-tui --join",
            "league-relay --join",
            "backup-wal.sh",
        ] {
            assert!(
                doc.contains(needle),
                "docs/vps-deployment.md missing `{needle}`"
            );
        }

        // Zero hardcoded XRPL seeds or API keys across all deployment files
        for (name, content) in [
            ("Caddyfile", &caddyfile),
            ("league-steward.service", &service),
            ("league-steward.env.example", &env_example),
            ("provision-ubuntu.sh", &provision),
            ("backup-wal.sh", &backup_sh),
            ("league-steward-backup.service", &backup_svc),
            ("league-steward-backup.timer", &backup_timer),
            ("docs/vps-deployment.md", &doc),
        ] {
            assert!(!content.contains("sEd"), "seed prefix found in {name}");
            assert!(
                !content.contains("sk-or-"),
                "API key prefix found in {name}"
            );
        }
    }

    #[test]
    fn serve_bootstrap_turn_span_with_slack_handle_join_sync_and_drand_wait_budget() {
        use crate::archivist::ArchivistEvent;

        let base_unix = DRAND_QUICKNET_GENESIS_UNIX + 60;
        assert!(
            ensure_drand_round_within_wait_budget(25, base_unix, MAX_DRAND_FUTURE_WAIT_SECS)
                .is_ok()
        );
        assert!(
            ensure_drand_round_within_wait_budget(1_000, base_unix, MAX_DRAND_FUTURE_WAIT_SECS)
                .is_err()
        );

        let tmp = TempDirGuard::new("turn_span_sync");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12 - 600) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let probe_sock = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe_sock.local_addr(), "port").port();
        drop(probe_sock);

        let cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4055,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 19,
            data_dir: data_dir.clone(),
            keyring_file,
            treasury_file,
            auto_prewarm_xrp: 400,
            max_turns: None,
            stop_file: None,
        };

        let base_url = format!("http://127.0.0.1:{port}");
        let client_dir = tmp.path().join("clients");
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(Arc::clone(&stop_bg));
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&base_url),
                "connect cli",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4055), s, id), "join");
            }
            stop_bg.store(true, Ordering::Relaxed);
        });

        let mut out = Vec::new();
        let sum = must(
            run_serve_with_client(
                &ledger_client,
                &cfg,
                vendored_exact_quicknet_sig,
                Some(&stop_flag),
                &mut out,
            ),
            "serve bootstrap turn span",
        );
        must(driver.join().map_err(|_| "driver panicked"), "driver join");
        assert_eq!(sum.seats_joined, 4);
        assert_eq!(sum.final_turn, 1);

        let arch_bytes = must(
            fs::read(data_dir.join(ARCHIVIST_FILENAME)),
            "read archivist",
        );
        let archivist = must(
            ArchivistMirror::from_json_slice(&arch_bytes),
            "parse archivist",
        );
        let mat = must(archivist.materialize(), "materialize archivist");
        let expected_span = u64::from(TurnPacePreset::LiveClub.turn_secs())
            .saturating_add(TURN_COMMIT_FINALITY_SLACK_SECS);
        assert_eq!(mat.turn_span_ripple_secs, expected_span);

        let anchored = archivist.events().iter().find_map(|ev| match ev {
            ArchivistEvent::Turn1Anchored {
                turn,
                turn_1_close_unix,
                window,
                ..
            } => Some((*turn, *turn_1_close_unix, *window)),
            _ => None,
        });
        let Some((anchored_turn, turn_1_close_unix, window)) = anchored else {
            panic!("expected ArchivistEvent::Turn1Anchored after all 4 seats joined");
        };
        assert_eq!(anchored_turn, 1);
        assert_eq!(
            window
                .commit_close_ripple
                .saturating_sub(window.open_ripple_close),
            expected_span
        );
        assert_eq!(
            mat.engine
                .state()
                .spec
                .drand_schedule
                .map(|s| s.turn_1_close_unix),
            turn_1_close_unix
        );
        assert_eq!(
            turn_1_close_unix,
            Some(
                window
                    .open_ripple_close
                    .saturating_add(XRPL_RIPPLE_EPOCH_UNIX)
                    .saturating_add(u64::from(TurnPacePreset::LiveClub.turn_secs()))
            )
        );
    }

    #[test]
    fn serve_resume_recovers_newer_sqlite_archivist_snapshot_for_market_seq() {
        use league_core::UNIT_SCALE;
        use league_seat_types::{AssetId, MarketAction, OfferProposal, OfferSide};

        let tmp = TempDirGuard::new("market_crash_recover");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12 - 600) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let alloc_port = || {
            let probe = must(TcpListener::bind(("127.0.0.1", 0)), "port");
            let port = must(probe.local_addr(), "port").port();
            drop(probe);
            port
        };

        let port1 = alloc_port();
        let base_cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: port1,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4056,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 23,
            data_dir: data_dir.clone(),
            keyring_file,
            treasury_file,
            auto_prewarm_xrp: 400,
            max_turns: None,
            stop_file: None,
        };

        let client_dir = tmp.path().join("clients");
        let client_dir_1 = client_dir.clone();
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_bg = Arc::clone(&stop1);
        let url1 = format!("http://127.0.0.1:{port1}");
        let d1 = std::thread::spawn(move || {
            let _guard = StopOnDrop(Arc::clone(&stop1_bg));
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url1.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url1),
                "connect 1",
            );
            for s in 0..4_u8 {
                let mut ks = must(
                    LocalKeyStore::open(&client_dir_1.join(format!("s{s}"))),
                    "ks",
                );
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4056), s, id), "join");
            }
            stop1_bg.store(true, Ordering::Relaxed);
        });
        let mut out1 = Vec::new();
        must(
            run_serve_with_client(
                &ledger_client,
                &base_cfg,
                vendored_exact_quicknet_sig,
                Some(&stop1),
                &mut out1,
            ),
            "serve 1",
        );
        must(d1.join().map_err(|_| "d1 panicked"), "d1 join");

        let arch_path = data_dir.join(ARCHIVIST_FILENAME);
        let stale_archivist_bytes = must(fs::read(&arch_path), "read pre-market archivist");
        let stale_events_len = must(
            ArchivistMirror::from_json_slice(&stale_archivist_bytes),
            "parse stale archivist",
        )
        .events()
        .len();

        let port2 = alloc_port();
        let cfg2 = ServeConfig {
            port: port2,
            ..base_cfg.clone()
        };
        let client_dir_2 = client_dir.clone();
        let stop2 = Arc::new(AtomicBool::new(false));
        let stop2_bg = Arc::clone(&stop2);
        let url2 = format!("http://127.0.0.1:{port2}");
        let action = MarketAction::PostOffer {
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
        let d2 = std::thread::spawn(move || {
            let _guard = StopOnDrop(Arc::clone(&stop2_bg));
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url2.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url2),
                "connect 2",
            );
            let mut ks0 = must(LocalKeyStore::open(&client_dir_2.join("s0")), "ks0");
            must(
                cli.submit_market_action(&mut ks0, TableId(4056), 1, 0, 1, action),
                "submit market action seq 1",
            );
            stop2_bg.store(true, Ordering::Relaxed);
        });
        let mut out2 = Vec::new();
        let sum2 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg2,
                vendored_exact_quicknet_sig,
                Some(&stop2),
                &mut out2,
            ),
            "serve 2",
        );
        must(d2.join().map_err(|_| "d2 panicked"), "d2 join");
        assert!(sum2.resumed);

        let newer_bytes = must(fs::read(&arch_path), "read post-market archivist");
        let newer_events_len = must(
            ArchivistMirror::from_json_slice(&newer_bytes),
            "parse newer archivist",
        )
        .events()
        .len();
        assert!(newer_events_len > stale_events_len);

        // Simulate crash right after SQLite committed `market_seq + ArchivistSnapshot` and before
        // `archivist.json` flushed to disk.
        must(
            fs::write(&arch_path, &stale_archivist_bytes),
            "rewind disk archivist",
        );

        let stop3 = AtomicBool::new(true);
        let cfg3 = ServeConfig {
            port: 0,
            ..base_cfg
        };
        let mut out3 = Vec::new();
        let sum3 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg3,
                vendored_exact_quicknet_sig,
                Some(&stop3),
                &mut out3,
            ),
            "serve 3 crash recover",
        );
        assert!(sum3.resumed);
        let recovered_bytes = must(fs::read(&arch_path), "read recovered archivist");
        let recovered_arch = must(
            ArchivistMirror::from_json_slice(&recovered_bytes),
            "parse recovered archivist",
        );
        assert_eq!(recovered_arch.events().len(), newer_events_len);
    }

    #[test]
    fn serve_survives_transient_poll_errors_during_settlement_and_writes_no_zero_hash_intents() {
        let tmp = TempDirGuard::new("transient_poll_retry");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12 - 600) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let probe_sock = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe_sock.local_addr(), "port").port();
        drop(probe_sock);

        let cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4057,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 29,
            data_dir: data_dir.clone(),
            keyring_file,
            treasury_file,
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };

        let base_url = format!("http://127.0.0.1:{port}");
        let client_dir = tmp.path().join("clients");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(stop_bg);
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&base_url),
                "connect driver",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4057), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                // Seat 3's HTTP submit triggers settlement and receives HTTP 500 when the beacon
                // fails transiently; daemon loop poll_once retries until settlement succeeds.
                let _ = cli.submit_turn_bundle(
                    &mut ks,
                    TableId(4057),
                    1,
                    s,
                    SealedOrderBundle::default(),
                );
            }
            // Wait for daemon loop to finish settling via `poll_once` retries (or shut down).
            let done_dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < done_dl {
                match run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 1,
                }) {
                    Ok(h) if h.turn >= 2 => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        });

        let beacon_attempts = std::sync::atomic::AtomicU32::new(0);
        let mut out = Vec::new();
        let sum = must(
            run_serve_with_client(
                &ledger_client,
                &cfg,
                |round| {
                    let n = beacon_attempts.fetch_add(1, Ordering::Relaxed) + 1;
                    if n <= 3 {
                        return Err(StewardError::DrandRelayFailed(format!(
                            "simulated transient drand failure attempt {n}"
                        )));
                    }
                    vendored_exact_quicknet_sig(round)
                },
                Some(&stop),
                &mut out,
            ),
            "serve transient retry",
        );
        must(driver.join().map_err(|_| "driver panicked"), "driver join");
        assert_eq!(sum.final_turn, 2);

        let out_txt = String::from_utf8_lossy(&out);
        assert!(out_txt.contains("\"event\":\"poll_error_retry\""));
        assert!(out_txt.contains("\"event\":\"turn_settled\""));

        let store = must(StewardStore::open(data_dir.join(SQLITE_FILENAME)), "store");
        let intents = must(store.list_tx_intents_for_turn(1), "turn 1 intents");
        assert!(!intents.is_empty());
        assert!(intents.iter().all(|row| {
            row.status == TxIntentStatus::ValidatedSuccess
                && row.precomputed_outer_hash != "00".repeat(32)
                && !row.candidate_outer_hashes.is_empty()
        }));
    }

    #[test]
    fn serve_resumes_cleanly_across_settling_post_sweep_and_pre_commit_crashes() {
        let tmp = TempDirGuard::new("settling_resume_e2e");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_consensus_headers_enabled(true);
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node.clone(), "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                max_attempts: 2,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let alloc_port = || {
            let probe = must(TcpListener::bind(("127.0.0.1", 0)), "port");
            let p = must(probe.local_addr(), "port").port();
            drop(probe);
            p
        };

        // 1. Settle Turn 1 cleanly.
        let p1 = alloc_port();
        let base_cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: p1,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4058,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 37,
            data_dir: data_dir.clone(),
            keyring_file,
            treasury_file,
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };
        let url1 = format!("http://127.0.0.1:{p1}");
        let client_dir = tmp.path().join("clients");
        let client_dir_1 = client_dir.clone();
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_bg = Arc::clone(&stop1);
        let d1 = std::thread::spawn(move || {
            let _guard = StopOnDrop(stop1_bg);
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url1.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url1),
                "connect d1",
            );
            for s in 0..4_u8 {
                let mut ks = must(
                    LocalKeyStore::open(&client_dir_1.join(format!("s{s}"))),
                    "ks",
                );
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4058), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(
                    LocalKeyStore::open(&client_dir_1.join(format!("s{s}"))),
                    "ks",
                );
                must(
                    cli.submit_turn_bundle(
                        &mut ks,
                        TableId(4058),
                        1,
                        s,
                        SealedOrderBundle::default(),
                    ),
                    "submit t1",
                );
            }
        });
        let mut out1 = Vec::new();
        let sum1 = must(
            run_serve_with_client(
                &ledger_client,
                &base_cfg,
                vendored_exact_quicknet_sig,
                Some(&stop1),
                &mut out1,
            ),
            "serve 1",
        );
        must(d1.join().map_err(|_| "d1 panicked"), "d1 join");
        assert_eq!(sum1.final_turn, 2);

        // 2. Simulate post-sweep crash: Archivist + Sweep intent reflect Turn 1 settled, while
        // SQLite `table_clock_state` remained on `Turn 1 Settling`.
        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db",
            );
            let mut post_sweep_clock = TableClockStateRow::new_turn(
                TableId(4058),
                1,
                TurnPacePreset::LiveClub,
                50,
                815_000_000,
                String::new(),
            );
            post_sweep_clock.phase = TableClockPhase::Settling;
            must(
                store.save_table_clock_state(&post_sweep_clock),
                "rewind clock to Settling Turn 1",
            );
        }

        // Restarting daemon must reconcile post-sweep parity cleanly (Turn 1 -> Turn 2), NOT fail Step 5,
        // then accept Turn 2 bundles and interrupt right before CommitWave (`pre-commit` crash).
        node.set_fail_after_submits(0, 50);
        let p2 = alloc_port();
        let cfg2 = ServeConfig {
            port: p2,
            max_turns: Some(2),
            ..base_cfg.clone()
        };
        let url2 = format!("http://127.0.0.1:{p2}");
        let client_dir_2 = client_dir;
        let stop2 = Arc::new(AtomicBool::new(false));
        let stop2_bg = Arc::clone(&stop2);
        let d2 = std::thread::spawn(move || {
            let _guard = StopOnDrop(Arc::clone(&stop2_bg));
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url2.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url2),
                "connect d2",
            );
            for s in 0..3_u8 {
                let mut ks = must(
                    LocalKeyStore::open(&client_dir_2.join(format!("s{s}"))),
                    "ks",
                );
                must(
                    cli.submit_turn_bundle(
                        &mut ks,
                        TableId(4058),
                        2,
                        s,
                        SealedOrderBundle::default(),
                    ),
                    "submit t2 early seats",
                );
            }
            let mut ks3 = must(LocalKeyStore::open(&client_dir_2.join("s3")), "ks3");
            let _ =
                cli.submit_turn_bundle(&mut ks3, TableId(4058), 2, 3, SealedOrderBundle::default());
            stop2_bg.store(true, Ordering::Relaxed);
        });
        let mut out2 = Vec::new();
        let sum2 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg2,
                vendored_exact_quicknet_sig,
                Some(&stop2),
                &mut out2,
            ),
            "serve 2 post-sweep recover + pre-commit stop",
        );
        must(d2.join().map_err(|_| "d2 panicked"), "d2 join");
        assert!(sum2.resumed);
        assert_eq!(sum2.final_turn, 2);

        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db 2",
            );
            let clock = must(store.load_table_clock_state(), "load clock")
                .unwrap_or_else(|| panic!("missing clock"));
            assert_eq!(clock.turn, 2);
            assert_eq!(clock.phase, TableClockPhase::Settling);
            assert!(must(store.list_tx_intents_for_turn(2), "t2 intents").is_empty());
        }

        // 3. Clear simulated XRPL outage and restart from Turn 2 `Settling` (`pre-commit`):
        // must resume Turn 2 settlement cleanly through Turn 3!
        node.set_fail_after_submits(0, 0);
        let cfg3 = ServeConfig {
            port: 0,
            max_turns: Some(2),
            ..base_cfg
        };
        let mut out3 = Vec::new();
        let sum3 = must(
            run_serve_with_client(
                &ledger_client,
                &cfg3,
                vendored_exact_quicknet_sig,
                None,
                &mut out3,
            ),
            "serve 3 pre-commit resume",
        );
        assert!(sum3.resumed);
        assert_eq!(sum3.final_turn, 3);
    }

    #[test]
    fn status_report_surfaces_validated_ledger_index_and_secret_free_tx_intents() {
        let tmp = TempDirGuard::new("status_intents");
        let data_dir = tmp.path().join("data");
        must(fs::create_dir_all(&data_dir), "mkdir data");
        let db_path = data_dir.join(SQLITE_FILENAME);

        let store = must(StewardStore::open(&db_path), "open store");
        let mut clock = TableClockStateRow::new_turn(
            TableId(5501),
            3,
            TurnPacePreset::LiveClub,
            42_100,
            815_000_000,
            "CC".repeat(32),
        );
        clock.phase = TableClockPhase::Settling;
        clock.last_validated_ledger_index = 42_123;
        must(store.save_table_clock_state(&clock), "save clock");
        must(
            store.upsert_tx_intent(&XrplTxIntentRow {
                turn: 3,
                step_idx: 0,
                tx_kind: "CommitWave".to_owned(),
                tickets: TxIntentTickets::default(),
                precomputed_outer_hash: "AA".repeat(32),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec!["AA".repeat(32)],
                reverted_outer_hashes: Vec::new(),
                signed_blob: "DEADBEEF01020304".to_owned(),
                submitted_at_ledger_a: 42_120,
                last_ledger_seq: 42_130,
                fee_drops: 20,
                status: TxIntentStatus::ValidatedSuccess,
            }),
            "upsert commit intent",
        );
        must(
            store.upsert_tx_intent(&XrplTxIntentRow {
                turn: 3,
                step_idx: 1,
                tx_kind: "RevealWave".to_owned(),
                tickets: TxIntentTickets::default(),
                precomputed_outer_hash: "BB".repeat(32),
                inner_hashes: Vec::new(),
                candidate_outer_hashes: vec!["BB".repeat(32)],
                reverted_outer_hashes: Vec::new(),
                signed_blob: "CAFEBABE".to_owned(),
                submitted_at_ledger_a: 42_122,
                last_ledger_seq: 42_132,
                fee_drops: 25,
                status: TxIntentStatus::Submitted,
            }),
            "upsert reveal intent",
        );
        drop(store);

        let report = must(run_status(&StatusConfig { data_dir }), "run_status");
        assert_eq!(report.last_validated_ledger_index, 42_123);
        assert_eq!(report.tx_intents_for_turn, 2);
        assert_eq!(
            report.tx_intents,
            vec![
                DaemonTxIntentSummary {
                    step_idx: 0,
                    tx_kind: "CommitWave".to_owned(),
                    status: "ValidatedSuccess".to_owned(),
                    last_ledger_seq: 42_130,
                    precomputed_outer_hash: "AA".repeat(32),
                },
                DaemonTxIntentSummary {
                    step_idx: 1,
                    tx_kind: "RevealWave".to_owned(),
                    status: "Submitted".to_owned(),
                    last_ledger_seq: 42_132,
                    precomputed_outer_hash: "BB".repeat(32),
                },
            ]
        );
        let serialized = must(serde_json::to_string(&report), "serialize status");
        assert!(!serialized.contains("DEADBEEF01020304"));
        assert!(!serialized.contains("CAFEBABE"));
        assert!(!serialized.contains("sEd"));

        // Backward compatibility with legacy status JSON lacking the new fields.
        let legacy_json = json!({
            "table_id": 5501,
            "turn": 1,
            "phase": "TalkAndMarket",
            "open_ledger_index": 100,
            "t_cancel_lock_unix": 200,
            "t_commit_close_unix": 300,
            "effective_t_commit_close_unix": null,
            "next_whisper_tick": 1,
            "seats_registered": 0,
            "seat_count": 4,
            "bundles_for_turn": 0,
            "tx_intents_for_turn": 0
        })
        .to_string();
        let legacy_parsed: DaemonStatusReport =
            must(serde_json::from_str(&legacy_json), "legacy status");
        assert_eq!(legacy_parsed.last_validated_ledger_index, 0);
        assert!(legacy_parsed.tx_intents.is_empty());
    }

    #[test]
    fn cleanup_fails_closed_on_rpc_pagination_lookup_and_steward_sweep_failures() {
        #[derive(Clone, Copy)]
        enum Mode {
            LedgerRpcError,
            LookupTransportError,
            MissingTxOnlyIgnored,
            ObjectsMarkerOverflow,
            StewardSweepTecFail,
        }

        struct CleanupMock {
            mode: Mode,
            steward_addr: String,
            seat0_addr: String,
        }

        impl Transport for CleanupMock {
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
                match method {
                    "server_info" => Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": 1,
                                "complete_ledgers": "1-999999",
                                "validated_ledger": { "seq": 50_000 }
                            }
                        }
                    })),
                    "fee" => Ok(json!({
                        "result": {
                            "drops": { "base_fee": "10", "open_ledger_fee": "10", "minimum_fee": "10" },
                            "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                        }
                    })),
                    "ledger" => match self.mode {
                        Mode::LedgerRpcError => Err("simulated ledger rpc down".to_owned()),
                        _ => Ok(json!({
                            "result": {
                                "ledger": { "ledger_index": 50_000, "close_time": 800_000_500 }
                            }
                        })),
                    },
                    "account_objects" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        match self.mode {
                            Mode::ObjectsMarkerOverflow => Ok(json!({
                                "result": {
                                    "account_objects": [],
                                    "marker": "forever-page"
                                }
                            })),
                            Mode::LookupTransportError | Mode::MissingTxOnlyIgnored
                                if acct == self.seat0_addr =>
                            {
                                Ok(json!({
                                    "result": {
                                        "account_objects": [{
                                            "LedgerEntryType": "Escrow",
                                            "Account": self.seat0_addr,
                                            "CancelAfter": 800_000_100,
                                            "PreviousTxnID": "11".repeat(32)
                                        }]
                                    }
                                }))
                            }
                            _ => Ok(json!({ "result": { "account_objects": [] } })),
                        }
                    }
                    "tx" => match self.mode {
                        Mode::LookupTransportError => Err("lookup tx transport timeout".to_owned()),
                        Mode::MissingTxOnlyIgnored => Ok(json!({
                            "result": { "status": "error", "error": "txnNotFound" }
                        })),
                        Mode::StewardSweepTecFail => Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 50_001,
                                "meta": { "TransactionResult": "tecUNFUNDED_PAYMENT" }
                            }
                        })),
                        _ => Ok(json!({
                            "result": {
                                "validated": true,
                                "ledger_index": 50_001,
                                "meta": { "TransactionResult": "tesSUCCESS" }
                            }
                        })),
                    },
                    "account_lines" => Ok(json!({ "result": { "lines": [] } })),
                    "account_info" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        let bal = if acct == self.steward_addr
                            && matches!(self.mode, Mode::StewardSweepTecFail)
                        {
                            "100000000"
                        } else {
                            "3000000"
                        };
                        Ok(json!({
                            "result": {
                                "account_data": {
                                    "Sequence": 5,
                                    "Balance": bal,
                                    "OwnerCount": 0
                                }
                            }
                        }))
                    }
                    "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }

        let steward = must(StandAloneAccount::generate_ed25519(), "steward");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "seat0");
        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            max_attempts: 1,
            ..SubmitPolicy::default()
        });

        let make_client = |mode: Mode| {
            let rpc = CleanupMock {
                mode,
                steward_addr: steward.address().to_owned(),
                seat0_addr: seat0.address().to_owned(),
            };
            must(
                Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
                "testnet mock",
            )
        };
        let keyring = StewardKeyRing {
            steward_account: steward
                .clone_ed25519()
                .unwrap_or_else(|e| panic!("st: {e}")),
            seat_accounts: vec![seat0.clone_ed25519().unwrap_or_else(|e| panic!("s0: {e}"))],
            regent_accounts: vec![None],
        };

        assert!(
            run_cleanup_with_client(
                &make_client(Mode::LedgerRpcError),
                &submitter,
                &keyring,
                treasury.address()
            )
            .is_err(),
            "validated ledger RPC error MUST fail closed in build_live_cleanup_plan"
        );
        assert!(
            run_cleanup_with_client(
                &make_client(Mode::LookupTransportError),
                &submitter,
                &keyring,
                treasury.address()
            )
            .is_err(),
            "lookup_tx transport error MUST propagate in resolve_escrow_offer_sequence"
        );
        let ok_missing_tx = must(
            run_cleanup_with_client(
                &make_client(Mode::MissingTxOnlyIgnored),
                &submitter,
                &keyring,
                treasury.address(),
            ),
            "txnNotFound on previous tx must gracefully yield Ok(None)",
        );
        assert_eq!(ok_missing_tx.cleanup.escrows_canceled, 0);

        let Err(page_err) = run_cleanup_with_client(
            &make_client(Mode::ObjectsMarkerOverflow),
            &submitter,
            &keyring,
            treasury.address(),
        ) else {
            panic!("remaining non-null account_objects marker after 64 pages MUST fail closed");
        };
        assert!(page_err.to_string().contains("exceeded 64 pages"));

        let Err(sweep_err) = run_cleanup_with_client(
            &make_client(Mode::StewardSweepTecFail),
            &submitter,
            &keyring,
            treasury.address(),
        ) else {
            panic!("Steward excess XRP reclaim failing with tecUNFUNDED_PAYMENT MUST fail closed");
        };
        assert!(matches!(
            sweep_err,
            StewardError::StandAlone(StandAloneError::TxFailed { ref result, .. })
                if result == "tecUNFUNDED_PAYMENT"
        ));
    }

    #[test]
    fn serve_keeps_healthz_alive_during_poll_error_retry_and_defers_busy_wal_shutdown() {
        // Verify OS signal watcher boots and drops cleanly without hanging.
        let sig_guard = must(spawn_signal_stop_watcher(), "spawn signal watcher");
        assert!(!sig_guard.flag().load(Ordering::Relaxed));
        drop(sig_guard);

        let tmp = TempDirGuard::new("degraded_healthz_wal_busy");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_consensus_headers_enabled(true);
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                max_attempts: 2,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );

        let probe = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe.local_addr(), "port").port();
        drop(probe);
        let base_url = format!("http://127.0.0.1:{port}");
        let cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4091,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 41,
            data_dir: data_dir.clone(),
            keyring_file,
            treasury_file,
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };

        let release_beacon = Arc::new(AtomicBool::new(false));
        let release_beacon_cb = Arc::clone(&release_beacon);
        let poll_errors_seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let poll_errors_cb = Arc::clone(&poll_errors_seen);
        let reader_holder = Arc::new(std::sync::Mutex::new(None::<rusqlite::Connection>));
        let reader_holder_bg = Arc::clone(&reader_holder);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let client_dir = tmp.path().join("clients");
        let db_path = data_dir.join(SQLITE_FILENAME);

        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(Arc::clone(&stop_bg));
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&base_url),
                "connect cli",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4091), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                // 4th bundle triggers early-advance while beacon fails transiently.
                let _ = cli.submit_turn_bundle(
                    &mut ks,
                    TableId(4091),
                    1,
                    s,
                    SealedOrderBundle::default(),
                );
            }

            let err_dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < err_dl && poll_errors_seen.load(Ordering::Relaxed) < 2 {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                poll_errors_seen.load(Ordering::Relaxed) >= 2,
                "expected daemon poll_error_retry attempts"
            );

            // `/v1/healthz` must still respond HTTP 200 OK while poll retries are active!
            let degraded_health = must(
                run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 3,
                    retry_delay_ms: 50,
                    timeout_secs: 3,
                }),
                "healthz during poll_error_retry",
            );
            assert_eq!(degraded_health.status, "ok");
            assert!(degraded_health.degraded);
            assert!(degraded_health.consecutive_poll_errors >= 1);
            assert!(
                degraded_health
                    .last_poll_error
                    .as_deref()
                    .is_some_and(|e| !e.contains("sEd"))
            );

            // Hold an active SQLite WAL snapshot across Turn 1->2 commit and daemon shutdown!
            let reader = must(rusqlite::Connection::open(&db_path), "open wal reader");
            must(
                reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM table_clock_state;"),
                "pin wal reader",
            );
            if let Ok(mut slot) = reader_holder_bg.lock() {
                *slot = Some(reader);
            }

            // Release transient outage so Turn 1->2 settles cleanly and exits on max_turns=1.
            release_beacon.store(true, Ordering::Relaxed);
            let settle_dl = Instant::now() + Duration::from_secs(15);
            while Instant::now() < settle_dl {
                if let Ok(h) = run_healthcheck(&HealthcheckConfig {
                    url: base_url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                }) && h.turn >= 2
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let mut out = Vec::new();
        let sum = must(
            run_serve_with_client(
                &ledger_client,
                &cfg,
                |round| {
                    if !release_beacon_cb.load(Ordering::Relaxed) {
                        poll_errors_cb.fetch_add(1, Ordering::Relaxed);
                        return Err(StewardError::DrandRelayFailed(
                            "simulated outage sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ".to_owned(),
                        ));
                    }
                    vendored_exact_quicknet_sig(round)
                },
                Some(&stop),
                &mut out,
            ),
            "serve completes cleanly despite busy WAL reader",
        );
        must(driver.join().map_err(|_| "driver panicked"), "driver join");
        if let Ok(mut slot) = reader_holder.lock() {
            *slot = None;
        }
        assert_eq!(sum.final_turn, 2);

        let out_txt = String::from_utf8_lossy(&out);
        assert!(out_txt.contains("\"event\":\"poll_error_retry\""));
        assert!(out_txt.contains("\"event\":\"poll_error_recovered\""));
        assert!(out_txt.contains("\"after_attempts\":"));
        assert!(out_txt.contains("\"event\":\"turn_settled\""));
        assert!(out_txt.contains("\"event\":\"wal_checkpoint_deferred\""));
        assert!(out_txt.contains("\"stage\":\"shutdown\""));
        assert!(out_txt.contains("\"event\":\"shutdown\""));
        assert!(!out_txt.contains("sEd"));
    }

    #[test]
    fn cli_help_trailing_flags_version_status_and_healthcheck_ux() {
        // 1. Expanded USAGE_TEXT documents all subcommands, env vars, sentinels, and exit codes.
        for needle in [
            "Preflight options",
            "Status options",
            "Cleanup options",
            "Healthcheck options",
            "STEWARD_TREASURY_FILE",
            "STEWARD_DATA_DIR",
            "STEWARD_KEYRING_FILE",
            "STEWARD_BACKEND",
            "STEWARD_RPC_URL",
            "STEWARD_PORT",
            "--prewarm-xrp",
            "auto-faucet",
            "all-AI seats",
            "--retries",
            "--retry-delay-ms",
            "--timeout-secs",
            "Exit codes:",
        ] {
            assert!(
                USAGE_TEXT.contains(needle),
                "USAGE_TEXT missing expected section/detail `{needle}`"
            );
        }
        for (line_idx, line) in USAGE_TEXT.lines().enumerate() {
            assert!(
                line.chars().count() <= 100,
                "USAGE_TEXT line {} exceeds 100 columns ({} cols): {line}",
                line_idx + 1,
                line.chars().count()
            );
        }

        // 2. Subcommand -V / --version behaves consistently with -h / --help.
        let empty_env = BTreeMap::new();
        for sub in ["serve", "preflight", "status", "cleanup", "healthcheck"] {
            for flag in ["-V", "--version"] {
                let (code, out, err) = run_cli_capture(&[sub, flag], &empty_env);
                assert_eq!(code, EXIT_OK, "{sub} {flag} err={err}");
                assert!(out.contains("league-steward "));
            }
        }

        // 3. Trailing unknown flags & positional typos fail cleanly with unrecognized/positional errors
        // (never `<arg> requires a value`) and emit the `--help` footer.
        for (args, expected_substr) in [
            (
                vec!["status", "--json"],
                "unrecognized status flag `--json`",
            ),
            (
                vec!["serve", "--verbose"],
                "unrecognized serve flag `--verbose`",
            ),
            (
                vec!["healthcheck", "--json"],
                "unrecognized healthcheck flag `--json`",
            ),
            (
                vec!["preflight", "--json"],
                "unrecognized preflight flag `--json`",
            ),
            (
                vec!["cleanup", "--json"],
                "unrecognized cleanup flag `--json`",
            ),
            (
                vec!["status", "/var/lib/ml"],
                "unexpected positional argument `/var/lib/ml` for `status`",
            ),
            (
                vec!["healthcheck", "http://127.0.0.1:8470"],
                "unexpected positional argument `http://127.0.0.1:8470` for `healthcheck`",
            ),
            (vec!["serve", "--port"], "--port requires a value"),
        ] {
            let (code, _, stderr_txt) = run_cli_capture(&args, &empty_env);
            assert_eq!(code, EXIT_USER_ERROR);
            assert!(
                stderr_txt.contains(expected_substr),
                "expected `{expected_substr}` in stderr `{stderr_txt}`"
            );
            assert!(
                !stderr_txt.contains("--json requires a value")
                    && !stderr_txt.contains("--verbose requires a value")
                    && !stderr_txt.contains("/var/lib/ml requires a value")
                    && !stderr_txt.contains("http://127.0.0.1:8470 requires a value"),
                "misleading missing-value diagnostic in `{stderr_txt}`"
            );
            assert!(
                stderr_txt.contains("Run 'league-steward --help' for usage."),
                "missing --help footer in `{stderr_txt}`"
            );
            assert_eq!(
                stderr_txt.to_ascii_lowercase().matches("--help").count(),
                1,
                "duplicated --help prompt in `{stderr_txt}`"
            );
        }

        // 4. Uninitialized status gives domain-accurate --data-dir / serve hint instead of WAL secret hint.
        let tmp = TempDirGuard::new("ux_diag");
        let missing_dir = tmp.path().join("does_not_exist");
        let st_err = run_status(&StatusConfig {
            data_dir: missing_dir.clone(),
        })
        .err()
        .unwrap_or_else(|| panic!("expected missing status DB error"));
        assert_eq!(st_err.code(), "STEWARD_STORAGE");
        let st_se = st_err.to_structured_error();
        assert_eq!(st_se.code, "STEWARD_STORAGE");
        assert!(st_se.hint.contains("--data-dir"));
        assert!(st_se.hint.contains("serve"));
        assert!(!st_se.hint.contains("secret seeds are written"));

        // 5. run_healthcheck surfaces scrubbed JSON error/detail from non-200 replies and sets retryable=true.
        let listener = must(TcpListener::bind(("127.0.0.1", 0)), "bind mock 503 healthz");
        let port = must(listener.local_addr(), "mock 503 addr").port();
        let body = serde_json::json!({
            "error": "table settlement temporarily degraded; retry",
            "detail": "relay timeout sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r"
        })
        .to_string();
        let raw_http = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let srv_th = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(raw_http.as_bytes());
            }
        });
        let hc_err = run_healthcheck(&HealthcheckConfig {
            url: format!("http://127.0.0.1:{port}"),
            retries: 1,
            retry_delay_ms: 0,
            timeout_secs: 2,
        })
        .err()
        .unwrap_or_else(|| panic!("expected healthcheck 503 failure"));
        let _ = srv_th.join();
        assert_eq!(hc_err.code(), "STEWARD_PROTOCOL");
        let hc_se = hc_err.to_structured_error();
        assert!(hc_se.retryable);
        assert!(hc_se.hint.contains("/v1/healthz"));
        let hc_text = hc_se.format_text();
        assert!(hc_text.contains("HTTP 503"));
        assert!(hc_text.contains("table settlement temporarily degraded"));
        assert!(!hc_text.contains("sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r"));
    }

    #[test]
    fn cli_parsing_cleanup_dry_run_recycle_buffer_and_reconcile_flags() {
        for needle in [
            "league-steward cleanup",
            "--dry-run",
            "--recycle-buffer-xrp <u64>",
            "league-steward reconcile",
            "Reconcile options",
            "--apply",
        ] {
            assert!(
                USAGE_TEXT.contains(needle),
                "USAGE_TEXT missing Wave 24 CLI option/command `{needle}`"
            );
        }
        for (line_idx, line) in USAGE_TEXT.lines().enumerate() {
            assert!(
                line.chars().count() <= 100,
                "USAGE_TEXT line {} exceeds 100 columns ({} cols): {line}",
                line_idx + 1,
                line.chars().count()
            );
        }

        let empty_env = BTreeMap::new();
        for flag in ["-V", "--version"] {
            let (code, out, err) = run_cli_capture(&["reconcile", flag], &empty_env);
            assert_eq!(code, EXIT_OK, "reconcile {flag} err={err}");
            assert!(out.contains("league-steward "));
        }
        for flag in ["-h", "--help"] {
            let (code, out, err) = run_cli_capture(&["reconcile", flag], &empty_env);
            assert_eq!(code, EXIT_OK, "reconcile {flag} err={err}");
            assert!(out.contains("Reconcile options"));
        }
        let (_, _, unknown_sub_err) = run_cli_capture(&["missing-cmd"], &empty_env);
        assert!(unknown_sub_err.contains("reconcile"));

        let tmp = TempDirGuard::new("wave24_cli");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let kr_file = secrets_dir.join("keyring.json");
        let tr_file = secrets_dir.join("treasury.json");
        let data_s = data_dir.to_string_lossy().into_owned();
        let kr_s = kr_file.to_string_lossy().into_owned();
        let tr_s = tr_file.to_string_lossy().into_owned();

        // Cleanup defaults & `--dry-run --recycle-buffer-xrp 5`
        let cl_default = must(
            parse_cli_args(
                &[
                    "cleanup".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    tr_s.clone(),
                ],
                |_| None,
            ),
            "cleanup defaults",
        );
        assert!(matches!(
            cl_default,
            DaemonCommand::Cleanup(CleanupConfig {
                dry_run: false,
                recycle_buffer_xrp: DEFAULT_RECYCLE_BUFFER_XRP,
                backend: DaemonBackend::Testnet,
                ..
            })
        ));
        let cl_dry = must(
            parse_cli_args(
                &[
                    "cleanup".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    tr_s.clone(),
                    "--backend".to_owned(),
                    "standalone".to_owned(),
                    "--rpc-url".to_owned(),
                    "http://127.0.0.1:5005".to_owned(),
                    "--dry-run".to_owned(),
                    "--recycle-buffer-xrp=5".to_owned(),
                ],
                |_| None,
            ),
            "cleanup dry-run",
        );
        assert!(matches!(
            cl_dry,
            DaemonCommand::Cleanup(CleanupConfig {
                dry_run: true,
                recycle_buffer_xrp: 5,
                backend: DaemonBackend::Standalone,
                ..
            })
        ));

        // Reconcile env fallback + `--apply`
        let mut rec_env = BTreeMap::new();
        rec_env.insert("STEWARD_DATA_DIR", data_s.as_str());
        rec_env.insert("STEWARD_KEYRING_FILE", kr_s.as_str());
        rec_env.insert("STEWARD_TREASURY_FILE", tr_s.as_str());
        rec_env.insert("STEWARD_BACKEND", "standalone");
        rec_env.insert("STEWARD_RPC_URL", "http://127.0.0.1:5005");
        let rec_audit = must(
            parse_cli_args(&["reconcile".to_owned()], |k| {
                rec_env.get(k).map(|v| (*v).to_owned())
            }),
            "reconcile audit env",
        );
        assert!(matches!(
            rec_audit,
            DaemonCommand::Reconcile(ReconcileConfig {
                apply: false,
                backend: DaemonBackend::Standalone,
                ..
            })
        ));
        let rec_apply = must(
            parse_cli_args(
                &[
                    "reconcile".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    tr_s.clone(),
                    "--apply".to_owned(),
                ],
                |_| None,
            ),
            "reconcile apply",
        );
        assert!(matches!(
            rec_apply,
            DaemonCommand::Reconcile(ReconcileConfig {
                apply: true,
                backend: DaemonBackend::Testnet,
                rpc_url: None,
                ..
            })
        ));

        // Fail-closed CLI rejections across boolean value, overflow, positional, containment
        let kr_in_data_s = data_dir.join("keyring.json").to_string_lossy().into_owned();
        for (args, expected_substr) in [
            (
                vec!["cleanup", "--dry-run=true"],
                "boolean flag and does not take a value",
            ),
            (
                vec!["cleanup", "--recycle-buffer-xrp", "abc"],
                "expected u64",
            ),
            (
                vec!["cleanup", "--recycle-buffer-xrp", "18446744073710"],
                "overflows drop conversion",
            ),
            (
                vec!["cleanup", "extra-pos"],
                "unexpected positional argument",
            ),
            (
                vec!["reconcile", "--apply=true"],
                "boolean flag and does not take a value",
            ),
            (
                vec!["reconcile", "--json"],
                "unrecognized reconcile flag `--json`",
            ),
            (
                vec!["reconcile", "/tmp/data"],
                "unexpected positional argument `/tmp/data` for `reconcile`",
            ),
            (
                vec![
                    "reconcile",
                    "--backend",
                    "testnet",
                    "--rpc-url",
                    "http://127.0.0.1:5005",
                ],
                "--rpc-url is only valid with --backend standalone",
            ),
            (
                vec!["reconcile", "--backend", "standalone"],
                "--backend standalone requires --rpc-url",
            ),
            (
                vec![
                    "reconcile",
                    "--data-dir",
                    data_s.as_str(),
                    "--keyring-file",
                    kr_in_data_s.as_str(),
                    "--treasury-file",
                    tr_s.as_str(),
                ],
                "inside --data-dir",
            ),
        ] {
            let (code, _, stderr_txt) = run_cli_capture(&args, &empty_env);
            assert_eq!(
                code, EXIT_USER_ERROR,
                "expected EXIT_USER_ERROR for {args:?}, stderr={stderr_txt}"
            );
            assert!(
                stderr_txt.contains(expected_substr),
                "expected `{expected_substr}` in stderr for {args:?}: `{stderr_txt}`"
            );
        }
    }

    #[test]
    fn cleanup_dry_run_recycle_buffer_and_live_server_info_calibration() {
        use std::sync::atomic::AtomicUsize;

        struct CalibratedCleanupMock {
            steward_addr: String,
            seat0_addr: String,
            regent0_addr: String,
            submit_count: Arc<AtomicUsize>,
        }

        impl Transport for CalibratedCleanupMock {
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
                match method {
                    "server_info" => Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": TESTNET_NETWORK_ID,
                                "complete_ledgers": "1-999999",
                                "validated_ledger": {
                                    "seq": 50_000,
                                    "reserve_base_xrp": 2.0,
                                    "reserve_inc_xrp": 0.5,
                                    "base_fee_xrp": 0.0005
                                }
                            }
                        }
                    })),
                    "fee" => Ok(json!({
                        "result": {
                            "drops": { "base_fee": "500", "open_ledger_fee": "500", "minimum_fee": "500" },
                            "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                        }
                    })),
                    "ledger" => Ok(json!({
                        "result": {
                            "ledger": { "ledger_index": 50_000, "close_time": 800_000_500 }
                        }
                    })),
                    "account_objects" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        if acct == self.steward_addr {
                            Ok(json!({
                                "result": {
                                    "account_objects": [
                                        {
                                            "LedgerEntryType": "Credential",
                                            "Issuer": self.steward_addr,
                                            "Subject": self.seat0_addr,
                                            "CredentialType": hex::encode_upper(b"SEAT_HUMAN")
                                        },
                                        {
                                            "LedgerEntryType": "Oracle",
                                            "Owner": self.steward_addr,
                                            "OracleDocumentID": 9
                                        },
                                        {
                                            "LedgerEntryType": "PermissionedDomain",
                                            "Owner": self.steward_addr,
                                            "index": "DD".repeat(32)
                                        }
                                    ]
                                }
                            }))
                        } else if acct == self.seat0_addr {
                            Ok(json!({
                                "result": {
                                    "account_objects": [
                                        {
                                            "LedgerEntryType": "Escrow",
                                            "Account": self.seat0_addr,
                                            "CancelAfter": 800_000_100,
                                            "PreviousTxnID": "11".repeat(32)
                                        },
                                        {
                                            "LedgerEntryType": "Escrow",
                                            "Account": self.seat0_addr,
                                            "CancelAfter": 800_000_900,
                                            "PreviousTxnID": "22".repeat(32)
                                        },
                                        {
                                            "LedgerEntryType": "Check",
                                            "Account": self.seat0_addr,
                                            "Destination": self.regent0_addr,
                                            "index": "CC".repeat(32)
                                        }
                                    ]
                                }
                            }))
                        } else {
                            Ok(json!({ "result": { "account_objects": [] } }))
                        }
                    }
                    "tx" => {
                        let hash = params["transaction"].as_str().unwrap_or_default();
                        if hash == "11".repeat(32) {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 49_999,
                                    "tx_json": { "Sequence": 0, "TicketSequence": 77 },
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        } else {
                            Ok(json!({
                                "result": {
                                    "validated": true,
                                    "ledger_index": 50_001,
                                    "meta": { "TransactionResult": "tesSUCCESS" }
                                }
                            }))
                        }
                    }
                    "account_lines" => Ok(json!({
                        "result": {
                            "lines": [
                                {
                                    "account": self.steward_addr,
                                    "currency": "MKT",
                                    "balance": "12.5",
                                    "limit": "1000000"
                                },
                                {
                                    "account": self.steward_addr,
                                    "currency": "R00",
                                    "balance": "0",
                                    "limit": "1000000"
                                }
                            ]
                        }
                    })),
                    "account_info" => {
                        let acct = params["account"].as_str().unwrap_or_default();
                        let (bal, owners) = if acct == self.steward_addr {
                            ("40000000", 2_u64)
                        } else if acct == self.seat0_addr {
                            ("20000000", 2_u64)
                        } else if acct == self.regent0_addr {
                            ("10000000", 1_u64)
                        } else {
                            return Ok(json!({ "result": { "error": "actNotFound" } }));
                        };
                        Ok(json!({
                            "result": {
                                "account_data": {
                                    "Sequence": 5,
                                    "Balance": bal,
                                    "OwnerCount": owners
                                }
                            }
                        }))
                    }
                    "submit" => {
                        self.submit_count.fetch_add(1, Ordering::Relaxed);
                        Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                    }
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }

        let steward = must(StandAloneAccount::generate_ed25519(), "steward");
        let seat0 = must(StandAloneAccount::generate_ed25519(), "seat0");
        let regent0 = must(StandAloneAccount::generate_ed25519(), "regent0");
        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let keyring = StewardKeyRing {
            steward_account: steward,
            seat_accounts: vec![seat0],
            regent_accounts: vec![Some(regent0)],
        };
        let submit_count = Arc::new(AtomicUsize::new(0));
        let rpc = CalibratedCleanupMock {
            steward_addr: keyring.steward_account.address().to_owned(),
            seat0_addr: keyring.seat_accounts[0].address().to_owned(),
            regent0_addr: keyring.regent_accounts[0]
                .as_ref()
                .map_or_else(String::new, |r| r.address().to_owned()),
            submit_count: Arc::clone(&submit_count),
        };
        let client = must(
            Testnet::with_transport(rpc, "https://s.altnet", "https://faucet"),
            "calibrated client",
        );

        // 1. `--dry-run` with `3 XRP` buffer performs 0 submits and emits full calibrated preview.
        let dry = must(
            run_cleanup_dry_run_with_client(
                &client,
                &keyring,
                treasury.address(),
                3 * DROPS_PER_XRP,
            ),
            "dry run cleanup",
        );
        assert_eq!(submit_count.load(Ordering::Relaxed), 0);
        assert!(dry.dry_run);
        assert_eq!(dry.tx_submitted, 0);
        assert_eq!(dry.treasury_address, treasury.address());
        assert_eq!(dry.recycle_buffer_drops, 3 * DROPS_PER_XRP);
        assert_eq!(dry.reserve_params.base_reserve_drops, 2_000_000);
        assert_eq!(dry.reserve_params.owner_reserve_drops, 500_000);
        assert_eq!(dry.reserve_params.base_fee_drops, 500);
        assert_eq!(dry.plan.base_reserve_drops, 2_000_000);
        assert_eq!(dry.plan.owner_reserve_drops, 500_000);
        assert_eq!(dry.plan.recycle_buffer_drops, 3 * DROPS_PER_XRP);
        assert_eq!(dry.plan.escrows.len(), 1);
        assert_eq!(dry.plan.escrows[0].offer_sequence, 77);
        assert_eq!(
            dry.skipped_unexpired_escrows,
            vec![CleanupSkippedEscrow {
                owner_address: keyring.seat_accounts[0].address().to_owned(),
                cancel_after_ripple: 800_000_900,
                validated_close_time_ripple: 800_000_500,
            }]
        );
        assert_eq!(
            dry.positive_iou_clawbacks,
            vec![CleanupPlannedClawback {
                seat_address: keyring.seat_accounts[0].address().to_owned(),
                currency: "MKT".to_owned(),
                balance_milli: 12_500,
            }]
        );
        // base=2M, owner=0.5M, buffer=3M, fee_headroom=2*500=1000 drops across all 3 accounts:
        // seat0:   20_000_000 - (2_000_000 + 2*500_000 + 3_000_000 + 1_000) = 13_999_000
        // regent0: 10_000_000 - (2_000_000 + 1*500_000 + 3_000_000 + 1_000) =  4_499_000
        // steward: 40_000_000 - (2_000_000 + 2*500_000 + 3_000_000 + 1_000) = 33_999_000
        assert_eq!(
            dry.projected_account_sweeps,
            vec![
                CleanupProjectedSweep {
                    account_address: keyring.seat_accounts[0].address().to_owned(),
                    role: "seat".to_owned(),
                    balance_drops: 20_000_000,
                    owner_count: 2,
                    projected_sweepable_drops: 13_999_000,
                },
                CleanupProjectedSweep {
                    account_address: keyring.regent_accounts[0]
                        .as_ref()
                        .map_or_else(String::new, |r| r.address().to_owned()),
                    role: "regent".to_owned(),
                    balance_drops: 10_000_000,
                    owner_count: 1,
                    projected_sweepable_drops: 4_499_000,
                },
                CleanupProjectedSweep {
                    account_address: keyring.steward_account.address().to_owned(),
                    role: "steward".to_owned(),
                    balance_drops: 40_000_000,
                    owner_count: 2,
                    projected_sweepable_drops: 33_999_000,
                },
            ]
        );
        assert_eq!(dry.projected_total_xrp_swept_drops, 52_497_000);
        let dry_json = must(serde_json::to_string(&dry), "serialize dry run");
        assert!(!dry_json.contains("sEd"));

        // 2. Live execution honors custom `--recycle-buffer-xrp` (`5 XRP` vs `0 XRP`) and calibrated reserve/fee.
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            ..SubmitPolicy::default()
        });
        let live_5 = must(
            run_cleanup_with_client_and_buffer(
                &client,
                &submitter,
                &keyring,
                treasury.address(),
                5 * DROPS_PER_XRP,
            ),
            "live cleanup 5 XRP buffer",
        );
        // 5 XRP buffer reduces each account by an extra 2 XRP (6 XRP total vs dry-run 3 XRP buffer):
        // seat0: 11_999_000, regent0: 2_499_000, steward: 31_999_000 -> 46_497_000 drops!
        assert_eq!(live_5.cleanup.xrp_swept_drops, 14_498_000);
        assert_eq!(live_5.steward_xrp_swept_drops, 31_999_000);
        assert_eq!(live_5.total_xrp_swept_drops, 46_497_000);
        assert!(submit_count.load(Ordering::Relaxed) > 0);

        let live_0 = must(
            run_cleanup_with_client_and_buffer(
                &client,
                &submitter,
                &keyring,
                treasury.address(),
                0,
            ),
            "live cleanup 0 XRP buffer",
        );
        assert_eq!(live_0.total_xrp_swept_drops, 61_497_000);

        // 3. End-to-end `execute_cli cleanup --dry-run` against real loopback standalone RPC emits JSON cleanly.
        let mock_xrpl = LoopbackMockXrplServer::start();
        let tmp = TempDirGuard::new("cli_cleanup_dry_run");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let kr_file = secrets_dir.join("keyring.json");
        let tr_file = secrets_dir.join("treasury.json");
        let _ = must(
            generate_and_save_steward_keyring(
                &kr_file,
                &data_dir,
                STANDALONE_NETWORK_ID,
                88,
                &[false, false, false, false],
            ),
            "gen standalone keyring",
        );
        let empty_env = BTreeMap::new();
        let data_s = data_dir.to_string_lossy().into_owned();
        let kr_s = kr_file.to_string_lossy().into_owned();
        let tr_s = tr_file.to_string_lossy().into_owned();
        let (code, out, err) = run_cli_capture(
            &[
                "cleanup",
                "--data-dir",
                &data_s,
                "--keyring-file",
                &kr_s,
                "--treasury-file",
                &tr_s,
                "--backend",
                "standalone",
                "--rpc-url",
                &mock_xrpl.url,
                "--dry-run",
                "--recycle-buffer-xrp",
                "4",
            ],
            &empty_env,
        );
        assert_eq!(code, EXIT_OK, "cli cleanup --dry-run failed: err={err}");
        let cli_dry: DaemonCleanupDryRunReport =
            must(serde_json::from_str(&out), "parse cli dry-run JSON");
        assert!(cli_dry.dry_run);
        assert_eq!(cli_dry.tx_submitted, 0);
        assert_eq!(cli_dry.recycle_buffer_drops, 4 * DROPS_PER_XRP);
        assert_eq!(cli_dry.treasury_address, GENESIS_ACCOUNT_ADDRESS);
        assert!(!out.contains("sEd"));
    }

    #[test]
    fn reconcile_subcommand_audit_apply_resubmit_and_step5_completion() {
        struct ReconcileTransport {
            inner: ScriptedXrplNode,
            stub_submit: std::rc::Rc<std::cell::Cell<bool>>,
            submit_calls: std::rc::Rc<std::cell::Cell<usize>>,
        }

        impl Transport for ReconcileTransport {
            fn post(&self, url: &str, body: &Value) -> Result<Value, String> {
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if method == "submit" {
                    self.submit_calls
                        .set(self.submit_calls.get().saturating_add(1));
                    if self.stub_submit.get() {
                        return Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }));
                    }
                }
                self.inner.post(url, body)
            }
        }

        let tmp = TempDirGuard::new("reconcile_e2e");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let keyring_file = secrets_dir.join("keyring.json");
        let treasury_file = secrets_dir.join("treasury.json");

        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_consensus_headers_enabled(true);
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12) - XRPL_RIPPLE_EPOCH_UNIX);
        let stub_submit = std::rc::Rc::new(std::cell::Cell::new(false));
        let submit_calls = std::rc::Rc::new(std::cell::Cell::new(0_usize));
        let wrapper = ReconcileTransport {
            inner: node.clone(),
            stub_submit: std::rc::Rc::clone(&stub_submit),
            submit_calls: std::rc::Rc::clone(&submit_calls),
        };
        let testnet = must(
            Testnet::with_transport(wrapper, "https://s.altnet", "https://faucet"),
            "testnet",
        );

        let base_reconcile_cfg = ReconcileConfig {
            data_dir: data_dir.clone(),
            keyring_file: keyring_file.clone(),
            treasury_file: treasury_file.clone(),
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            apply: false,
        };

        // 1. Uninitialized state directory returns structured STEWARD_STORAGE error with hint.
        let uninit_err = run_reconcile_with_client(&testnet, &base_reconcile_cfg)
            .err()
            .unwrap_or_else(|| panic!("expected uninitialized reconcile error"));
        assert_eq!(uninit_err.code(), "STEWARD_STORAGE");
        assert!(uninit_err.to_structured_error().hint.contains("serve"));

        // Incomplete state directory (DB exists without archivist/keyring) fails closed.
        must(fs::create_dir_all(&data_dir), "mkdir data");
        drop(must(
            StewardStore::open(data_dir.join(SQLITE_FILENAME)),
            "create empty db",
        ));
        let partial_err = run_reconcile_with_client(&testnet, &base_reconcile_cfg)
            .err()
            .unwrap_or_else(|| panic!("expected incomplete reconcile error"));
        assert_eq!(partial_err.code(), "STEWARD_STORAGE");
        assert!(partial_err.to_string().contains("archivist.json=false"));
        let _ = fs::remove_dir_all(&data_dir);

        // 2. Settle Turn 1 cleanly via `run_serve_with_client`.
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                max_attempts: 2,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );
        let probe = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe.local_addr(), "port").port();
        drop(probe);
        let url = format!("http://127.0.0.1:{port}");
        let serve_cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4099,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 49,
            data_dir: data_dir.clone(),
            keyring_file: keyring_file.clone(),
            treasury_file: treasury_file.clone(),
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };
        let client_dir = tmp.path().join("clients");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(stop_bg);
            let dl = Instant::now() + Duration::from_secs(30);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url),
                "connect cli",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4099), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                must(
                    cli.submit_turn_bundle(
                        &mut ks,
                        TableId(4099),
                        1,
                        s,
                        SealedOrderBundle::default(),
                    ),
                    "submit t1",
                );
            }
        });
        let mut serve_out = Vec::new();
        let sum = must(
            run_serve_with_client(
                &ledger_client,
                &serve_cfg,
                vendored_exact_quicknet_sig,
                Some(&stop),
                &mut serve_out,
            ),
            "serve settle t1",
        );
        must(driver.join().map_err(|_| "driver panicked"), "driver join");
        assert_eq!(sum.final_turn, 2);

        // 3. Audit clean state -> `IdleReady`.
        let idle = must(
            run_reconcile_with_client(&testnet, &base_reconcile_cfg),
            "reconcile idle",
        );
        assert_eq!(idle.table_id, 4099);
        assert_eq!(idle.network_id, TESTNET_NETWORK_ID);
        assert!(!idle.apply);
        assert!(matches!(
            idle.result,
            DaemonReconcileOutcomeSummary::IdleReady {
                turn: 2,
                ref phase,
                ref hint,
                ..
            } if phase == "TalkAndMarket" && hint.contains("league-steward serve")
        ));

        // 4. Simulate post-sweep crash on Turn 1 -> `reconcile --apply` completes Step 5 (`TurnCompleted`).
        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db step5",
            );
            let mut rewound = TableClockStateRow::new_turn(
                TableId(4099),
                1,
                TurnPacePreset::LiveClub,
                50,
                815_000_000,
                String::new(),
            );
            rewound.phase = TableClockPhase::Settling;
            must(store.save_table_clock_state(&rewound), "rewind clock t1");
        }
        let step5 = must(
            run_reconcile_with_client(
                &testnet,
                &ReconcileConfig {
                    apply: true,
                    ..base_reconcile_cfg.clone()
                },
            ),
            "reconcile step 5 apply",
        );
        assert!(step5.apply);
        assert!(matches!(
            step5.result,
            DaemonReconcileOutcomeSummary::TurnCompleted {
                completed_turn: 1,
                next_turn: Some(2),
                ref hint,
                ..
            } if hint.contains("league-steward serve")
        ));
        let st_after_step5 = must(
            run_status(&StatusConfig {
                data_dir: data_dir.clone(),
            }),
            "status after step 5",
        );
        assert_eq!(st_after_step5.turn, 2);
        assert_eq!(st_after_step5.phase, "TalkAndMarket");

        // 5. Seed in-flight `Submitted` intent on Turn 2 (`ResubmitExistingBlob`).
        let outer_hash = "AA".repeat(32);
        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db in_flight",
            );
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 2,
                    step_idx: 0,
                    tx_kind: "CommitWave".to_owned(),
                    tickets: TxIntentTickets {
                        outer_ticket: Some(55),
                        inner_tickets: vec![56, 57],
                    },
                    precomputed_outer_hash: outer_hash.clone(),
                    inner_hashes: vec!["11".repeat(32), "22".repeat(32)],
                    candidate_outer_hashes: vec![outer_hash.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "DEADBEEF01020304".to_owned(),
                    submitted_at_ledger_a: 10,
                    last_ledger_seq: 999_999,
                    fee_drops: 120,
                    status: TxIntentStatus::Submitted,
                }),
                "seed in-flight intent",
            );
        }

        // Preserve `serve` fail-closed halt while hinting both `reconcile` and `status`.
        let mut blocked_out = Vec::new();
        let halt_err = run_serve_with_client(
            &ledger_client,
            &serve_cfg,
            vendored_exact_quicknet_sig,
            Some(&AtomicBool::new(true)),
            &mut blocked_out,
        )
        .err()
        .unwrap_or_else(|| panic!("expected serve reconciliation_halt"));
        assert!(
            halt_err
                .to_string()
                .contains("league-steward reconcile --data-dir")
        );
        assert!(
            halt_err
                .to_string()
                .contains("league-steward status --data-dir")
        );
        assert!(
            halt_err
                .to_structured_error()
                .hint
                .contains("league-steward reconcile --data-dir")
        );
        assert!(halt_err.to_structured_error().hint.contains("--apply"));

        // Audit (`apply: false`) must emit ZERO `submit` RPCs and omit raw `signed_blob` hex!
        stub_submit.set(true);
        submit_calls.set(0);
        let audit_resubmit = must(
            run_reconcile_with_client(&testnet, &base_reconcile_cfg),
            "reconcile audit in_flight",
        );
        assert_eq!(submit_calls.get(), 0);
        assert!(matches!(
            audit_resubmit.result,
            DaemonReconcileOutcomeSummary::NeedsAction {
                turn: 2,
                step_idx: 0,
                ref tx_kind,
                tx_intent: Some(DaemonTxIntentSummary {
                    ref status,
                    last_ledger_seq: 999_999,
                    ref precomputed_outer_hash,
                    ..
                }),
                tickets: Some(TxIntentTickets {
                    outer_ticket: Some(55),
                    ref inner_tickets,
                }),
                ref candidate_outer_hashes,
                action: DaemonReconcileActionSummary::ResubmitExistingBlob {
                    signed_blob_bytes: 8,
                    last_ledger_seq: 999_999,
                    resubmitted: false,
                    preliminary_result: None,
                    ..
                },
                ref hint,
            } if tx_kind == "CommitWave"
                && status == "Submitted"
                && precomputed_outer_hash == &outer_hash
                && inner_tickets.as_slice() == [56, 57]
                && candidate_outer_hashes.as_slice() == [outer_hash.as_str()]
                && hint.contains("--apply")
        ));
        let audit_json = must(serde_json::to_string(&audit_resubmit), "ser audit");
        assert!(!audit_json.contains("DEADBEEF01020304"));
        assert!(!audit_json.contains("sEd"));

        // `--apply` executes 1 idempotent `submit` RPC (`resubmitted: true`).
        let applied_resubmit = must(
            run_reconcile_with_client(
                &testnet,
                &ReconcileConfig {
                    apply: true,
                    ..base_reconcile_cfg.clone()
                },
            ),
            "reconcile apply resubmit",
        );
        assert_eq!(submit_calls.get(), 1);
        assert!(matches!(
            applied_resubmit.result,
            DaemonReconcileOutcomeSummary::NeedsAction {
                action: DaemonReconcileActionSummary::ResubmitExistingBlob {
                    signed_blob_bytes: 8,
                    resubmitted: true,
                    ref preliminary_result,
                    ..
                },
                ..
            } if preliminary_result.as_deref() == Some("tesSUCCESS")
        ));

        // 6. Expired intent -> `ResignSameTickets`, permanently rejected -> `StepRejectedPermanent`.
        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db expire",
            );
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 2,
                    step_idx: 0,
                    tx_kind: "CommitWave".to_owned(),
                    tickets: TxIntentTickets {
                        outer_ticket: Some(55),
                        inner_tickets: vec![56, 57],
                    },
                    precomputed_outer_hash: outer_hash.clone(),
                    inner_hashes: vec!["11".repeat(32), "22".repeat(32)],
                    candidate_outer_hashes: vec![outer_hash.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "DEADBEEF01020304".to_owned(),
                    submitted_at_ledger_a: 1,
                    last_ledger_seq: 2,
                    fee_drops: 120,
                    status: TxIntentStatus::Submitted,
                }),
                "seed expired intent",
            );
        }
        let resign = must(
            run_reconcile_with_client(&testnet, &base_reconcile_cfg),
            "reconcile expired resign",
        );
        assert!(matches!(
            resign.result,
            DaemonReconcileOutcomeSummary::NeedsAction {
                turn: 2,
                step_idx: 0,
                action: DaemonReconcileActionSummary::ResignSameTickets {
                    outer_ticket: Some(55),
                    ref inner_tickets,
                    ..
                },
                ref hint,
                ..
            } if inner_tickets.as_slice() == [56, 57]
                && hint.contains("cannot be auto-resolved")
                && hint.contains("next_lls=")
        ));
        let resign_halt = run_serve_with_client(
            &ledger_client,
            &serve_cfg,
            vendored_exact_quicknet_sig,
            Some(&AtomicBool::new(true)),
            &mut Vec::new(),
        )
        .err()
        .unwrap_or_else(|| panic!("expected serve halt on ResignSameTickets"));
        assert!(
            resign_halt
                .to_structured_error()
                .hint
                .contains("cannot auto-resolve ResignSameTickets")
        );

        let rejected_hash = "BB".repeat(32);
        {
            let store = must(
                StewardStore::open(data_dir.join(SQLITE_FILENAME)),
                "open db rejected",
            );
            must(
                store.upsert_tx_intent(&XrplTxIntentRow {
                    turn: 2,
                    step_idx: 0,
                    tx_kind: "CommitWave".to_owned(),
                    tickets: TxIntentTickets::default(),
                    precomputed_outer_hash: rejected_hash.clone(),
                    inner_hashes: Vec::new(),
                    candidate_outer_hashes: vec![rejected_hash.clone()],
                    reverted_outer_hashes: Vec::new(),
                    signed_blob: "DEADBEEF".to_owned(),
                    submitted_at_ledger_a: 1,
                    last_ledger_seq: 999_999,
                    fee_drops: 100,
                    status: TxIntentStatus::RejectedPermanent,
                }),
                "seed rejected intent",
            );
        }
        let rej = must(
            run_reconcile_with_client(&testnet, &base_reconcile_cfg),
            "reconcile rejected",
        );
        assert!(matches!(
            rej.result,
            DaemonReconcileOutcomeSummary::StepRejectedPermanent {
                turn: 2,
                step_idx: 0,
                ref tx_kind,
                ref outer_hash,
                ref engine_result,
                ref hint,
            } if tx_kind == "CommitWave"
                && outer_hash == &rejected_hash
                && engine_result == "RejectedPermanent"
                && hint.contains("cannot be auto-resolved")
                && hint.contains("WAL")
        ));
        let rej_halt = run_serve_with_client(
            &ledger_client,
            &serve_cfg,
            vendored_exact_quicknet_sig,
            Some(&AtomicBool::new(true)),
            &mut Vec::new(),
        )
        .err()
        .unwrap_or_else(|| panic!("expected serve halt on StepRejectedPermanent"));
        assert!(
            rej_halt
                .to_structured_error()
                .hint
                .contains("cannot resolve StepRejectedPermanent")
        );
        let replace_hint = reconcile_needs_action_hint(&ReconcileAction::ReplaceOuterTicket {
            reverted_outer_hash: "CC".repeat(32),
            burned_outer_ticket: Some(12),
            preserved_inner_tickets: vec![13],
            preserved_inner_hashes: vec!["DD".repeat(32)],
        });
        assert!(replace_hint.contains("cannot be auto-resolved"));
        assert!(replace_hint.contains("WAL"));

        // 7. Wiped Testnet ledger triggers `NeedsPhoenixRehydration` audit summary with zero mutations.
        stub_submit.set(false);
        submit_calls.set(0);
        node.wipe_to_fresh_testnet(treasury.address());
        let phoenix = must(
            run_reconcile_with_client(&testnet, &base_reconcile_cfg),
            "reconcile phoenix",
        );
        assert_eq!(submit_calls.get(), 0);
        assert!(matches!(
            phoenix.result,
            DaemonReconcileOutcomeSummary::NeedsPhoenixRehydration { ref hint, .. }
                if hint.contains("league-steward serve")
        ));
        let phoenix_json = must(serde_json::to_string(&phoenix), "ser phoenix");
        assert!(!phoenix_json.contains("sEd"));

        // 8. End-to-end `execute_cli reconcile` over loopback standalone RPC prints secret-free JSON.
        let mock_xrpl = LoopbackMockXrplServer::start();
        let sa_client = must(
            StandAlone::connect_loopback(&mock_xrpl.url, Duration::from_secs(5)),
            "connect loopback standalone",
        );
        let sa_data = tmp.path().join("sa_data");
        let sa_kr = secrets_dir.join("sa_keyring.json");
        let sa_tr = secrets_dir.join("sa_treasury.json");
        let sa_cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            backend: DaemonBackend::Standalone,
            rpc_url: Some(mock_xrpl.url.clone()),
            table_id: 4100,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 51,
            data_dir: sa_data.clone(),
            keyring_file: sa_kr.clone(),
            treasury_file: sa_tr.clone(),
            auto_prewarm_xrp: 400,
            max_turns: None,
            stop_file: None,
        };
        let mut sa_out = Vec::new();
        let sa_sum = must(
            run_serve_with_client(
                &sa_client,
                &sa_cfg,
                vendored_exact_quicknet_sig,
                Some(&AtomicBool::new(true)),
                &mut sa_out,
            ),
            "bootstrap standalone table",
        );
        assert_eq!(sa_sum.table_id, 4100);
        let empty_env = BTreeMap::new();
        let sa_data_s = sa_data.to_string_lossy().into_owned();
        let sa_kr_s = sa_kr.to_string_lossy().into_owned();
        let sa_tr_s = sa_tr.to_string_lossy().into_owned();
        let (code, out, err) = run_cli_capture(
            &[
                "reconcile",
                "--data-dir",
                &sa_data_s,
                "--keyring-file",
                &sa_kr_s,
                "--treasury-file",
                &sa_tr_s,
                "--backend",
                "standalone",
                "--rpc-url",
                &mock_xrpl.url,
            ],
            &empty_env,
        );
        assert_eq!(code, EXIT_OK, "cli reconcile failed: err={err}");
        let cli_rep: DaemonReconcileReport =
            must(serde_json::from_str(&out), "parse cli reconcile JSON");
        assert_eq!(cli_rep.table_id, 4100);
        assert_eq!(cli_rep.network_id, STANDALONE_NETWORK_ID);
        assert!(!cli_rep.apply);
        assert!(matches!(
            cli_rep.result,
            DaemonReconcileOutcomeSummary::IdleReady { turn: 1, .. }
        ));
        assert!(!out.contains("sEd"));
    }

    #[test]
    fn transient_poll_policy_scales_by_pace_and_format_versions_reject_unsupported() {
        let season_policy =
            TransientPollRetryPolicy::for_schedule(TurnPacePreset::SeasonMode, None);
        assert_eq!(
            season_policy.max_attempts,
            SEASON_MODE_MAX_TRANSIENT_POLL_ERRORS
        );
        assert_eq!(season_policy.max_delay_ms, SEASON_MODE_MAX_POLL_BACKOFF_MS);
        assert_eq!(season_policy.delay_ms_for_attempt(1), 25);
        assert_eq!(season_policy.delay_ms_for_attempt(11), 25_600);
        assert_eq!(season_policy.delay_ms_for_attempt(12), 30_000);
        assert_eq!(season_policy.delay_ms_for_attempt(500), 30_000);

        let live_policy = TransientPollRetryPolicy::for_schedule(TurnPacePreset::LiveClub, None);
        assert_eq!(
            live_policy.max_attempts,
            LIVE_CLUB_MAX_TRANSIENT_POLL_ERRORS
        );
        assert_eq!(live_policy.max_delay_ms, LIVE_CLUB_MAX_POLL_BACKOFF_MS);
        assert_eq!(live_policy.delay_ms_for_attempt(10), 12_800);
        assert_eq!(live_policy.delay_ms_for_attempt(11), 15_000);

        let short_policy =
            TransientPollRetryPolicy::for_schedule(TurnPacePreset::SeasonMode, Some(12));
        assert_eq!(
            short_policy.max_attempts,
            SHORT_SCHEDULE_MAX_TRANSIENT_POLL_ERRORS
        );
        assert_eq!(
            short_policy.max_delay_ms,
            SHORT_SCHEDULE_MAX_POLL_BACKOFF_MS
        );
        assert_eq!(short_policy.delay_ms_for_attempt(10), 1_000);

        // Keyring and meta format_version backward compatibility + fail-closed checks.
        let tmp = TempDirGuard::new("format_versions");
        let data_dir = tmp.path().join("data");
        let kr_path = tmp.path().join("secrets").join("keyring.json");
        let _ = must(
            generate_and_save_steward_keyring(
                &kr_path,
                &data_dir,
                TESTNET_NETWORK_ID,
                99,
                &[true, false, true, false],
            ),
            "generate keyring",
        );
        let mut kr_json: Value = must(
            serde_json::from_slice(&must(fs::read(&kr_path), "read kr")),
            "parse kr",
        );
        assert_eq!(
            kr_json.get("format_version").and_then(Value::as_u64),
            Some(u64::from(STEWARD_KEYRING_FORMAT_VERSION))
        );
        let legacy_kr_path = tmp.path().join("secrets").join("legacy_kr.json");
        let mut legacy_kr = kr_json.clone();
        if let Some(obj) = legacy_kr.as_object_mut() {
            obj.remove("format_version");
        }
        must(
            fs::write(&legacy_kr_path, legacy_kr.to_string()),
            "write legacy kr",
        );
        assert!(load_steward_keyring(&legacy_kr_path, &data_dir, TESTNET_NETWORK_ID).is_ok());

        for bad_ver in [0_u32, STEWARD_KEYRING_FORMAT_VERSION + 1] {
            kr_json["format_version"] = json!(bad_ver);
            let bad_kr_path = tmp
                .path()
                .join("secrets")
                .join(format!("bad_{bad_ver}.json"));
            must(fs::write(&bad_kr_path, kr_json.to_string()), "write bad kr");
            let err = load_steward_keyring(&bad_kr_path, &data_dir, TESTNET_NETWORK_ID).err();
            assert!(
                err.as_ref()
                    .is_some_and(|e| e.to_string().contains("format_version")),
                "expected format_version error for keyring v{bad_ver}, got {err:?}"
            );
            let se = err
                .unwrap_or_else(|| panic!("expected keyring format_version error"))
                .to_structured_error();
            assert_eq!(se.code, "STEWARD_STORAGE");
            assert!(!se.hint.contains("SQLite WAL"));
            if bad_ver == 0 {
                assert!(se.hint.contains("restore"), "hint={}", se.hint);
            } else {
                assert!(
                    se.hint.contains("upgrade league-steward"),
                    "hint={}",
                    se.hint
                );
            }
        }

        let meta = DaemonMetaJson {
            format_version: DAEMON_META_FORMAT_VERSION,
            table_id: 99,
            network_id: TESTNET_NETWORK_ID,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            layout_seed: 1,
            seat_count: 4,
            human_seats: vec![0, 2],
            steward_address: "rSteward".to_owned(),
            seat_addresses: vec!["r0".into(), "r1".into(), "r2".into(), "r3".into()],
            boot_ledger_index: 10,
            last_observed_ledger: 10,
            last_genesis_hash: None,
        };
        let mut meta_val = must(serde_json::to_value(&meta), "meta val");
        if let Some(obj) = meta_val.as_object_mut() {
            obj.remove("format_version");
        }
        let legacy_meta = must(
            parse_daemon_meta_slice(meta_val.to_string().as_bytes(), "meta.json"),
            "parse legacy meta",
        );
        assert_eq!(legacy_meta.format_version, DAEMON_META_FORMAT_VERSION);

        for bad_ver in [0_u32, DAEMON_META_FORMAT_VERSION + 1] {
            meta_val["format_version"] = json!(bad_ver);
            let err = parse_daemon_meta_slice(meta_val.to_string().as_bytes(), "meta.json").err();
            assert!(
                err.as_ref()
                    .is_some_and(|e| e.to_string().contains("format_version")),
                "expected format_version error for meta v{bad_ver}, got {err:?}"
            );
            let se = err
                .unwrap_or_else(|| panic!("expected meta format_version error"))
                .to_structured_error();
            assert_eq!(se.code, "STEWARD_STORAGE");
            assert!(!se.hint.contains("SQLite WAL"));
            if bad_ver == 0 {
                assert!(se.hint.contains("restore"), "hint={}", se.hint);
            } else {
                assert!(
                    se.hint.contains("upgrade league-steward"),
                    "hint={}",
                    se.hint
                );
            }
        }
    }

    #[test]
    fn stage_c_help_hints_unused_treasury_healthcheck_port_and_retry_budget_exhaustion() {
        // 1. USAGE_TEXT documents runnable Examples, retry bounds, reconcile scope, standalone
        //    genesis sweep, offline status reader, and healthcheck degraded-vs-ok semantics <= 100 cols.
        for needle in [
            "Examples:",
            "league-steward preflight --treasury-file",
            "league-steward serve --backend testnet",
            "league-steward status --data-dir",
            "league-steward reconcile --data-dir",
            "league-steward reconcile --data-dir /var/lib/merchant-league --apply",
            "league-steward cleanup --data-dir /var/lib/merchant-league --dry-run",
            "league-steward healthcheck --url",
            "720 attempts",
            "80 attempts",
            "120 attempts",
            "read-only audit",
            "stand-alone",
            "genesis account",
            "offline zero-secret SQLite WAL reader",
            "\"degraded\": true",
        ] {
            assert!(
                USAGE_TEXT.contains(needle),
                "USAGE_TEXT missing Stage C item `{needle}`"
            );
        }
        for (line_idx, line) in USAGE_TEXT.lines().enumerate() {
            assert!(
                line.chars().count() <= 100,
                "USAGE_TEXT line {} exceeds 100 columns ({} cols): {line}",
                line_idx + 1,
                line.chars().count()
            );
        }
        assert!(
            USAGE_TEXT.contains("NeedsPhoenixRehydration runs on serve).\n\n  --data-dir"),
            "USAGE_TEXT Reconcile options prose must be separated from --data-dir by a blank line"
        );
        assert!(
            USAGE_TEXT.contains("(e.g. during poll retries).\n\n  --url"),
            "USAGE_TEXT Healthcheck options prose must be separated from --url by a blank line"
        );

        // 2. F-8c52a680: reconcile & cleanup --backend standalone skip unused --treasury-file check,
        //    while cleanup --backend testnet still enforces containment; healthcheck validates STEWARD_PORT.
        let tmp = TempDirGuard::new("stage_c_cli");
        let data_dir = tmp.path().join("data");
        let secrets_dir = tmp.path().join("secrets");
        let kr_file = secrets_dir.join("keyring.json");
        let inside_tr = data_dir.join("unused_treasury.json");
        let data_s = data_dir.to_string_lossy().into_owned();
        let kr_s = kr_file.to_string_lossy().into_owned();
        let inside_tr_s = inside_tr.to_string_lossy().into_owned();

        assert!(
            parse_cli_args(
                &[
                    "reconcile".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    inside_tr_s.clone(),
                ],
                |_| None,
            )
            .is_ok()
        );
        assert!(
            parse_cli_args(
                &[
                    "cleanup".to_owned(),
                    "--backend".to_owned(),
                    "standalone".to_owned(),
                    "--rpc-url".to_owned(),
                    "http://127.0.0.1:5005".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    inside_tr_s.clone(),
                ],
                |_| None,
            )
            .is_ok()
        );
        assert!(
            parse_cli_args(
                &[
                    "cleanup".to_owned(),
                    "--backend".to_owned(),
                    "testnet".to_owned(),
                    "--data-dir".to_owned(),
                    data_s.clone(),
                    "--keyring-file".to_owned(),
                    kr_s.clone(),
                    "--treasury-file".to_owned(),
                    inside_tr_s,
                ],
                |_| None,
            )
            .is_err()
        );

        let mut bad_port_env = BTreeMap::new();
        bad_port_env.insert("STEWARD_PORT", "notaport");
        let (hc_code, _, hc_err) = run_cli_capture(&["healthcheck"], &bad_port_env);
        assert_eq!(hc_code, EXIT_USER_ERROR);
        assert!(hc_err.contains("STEWARD_PORT"));

        // 3. F-15796d40: missing keyring & missing Testnet treasury emit file-specific hints.
        let missing_kr_err = load_steward_keyring(
            &secrets_dir.join("missing_kr.json"),
            &data_dir,
            TESTNET_NETWORK_ID,
        )
        .err()
        .unwrap_or_else(|| panic!("expected missing keyring error"));
        let missing_kr_se = missing_kr_err.to_structured_error();
        assert_eq!(missing_kr_se.code, "STEWARD_STORAGE");
        assert!(missing_kr_se.hint.contains("--keyring-file"));
        assert!(!missing_kr_se.hint.contains("SQLite WAL"));

        let _ = must(
            generate_and_save_steward_keyring(
                &kr_file,
                &data_dir,
                TESTNET_NETWORK_ID,
                777,
                &[false, false, false, false],
            ),
            "gen kr for cleanup",
        );
        let cleanup_missing_tr = run_cleanup_live(
            &CleanupConfig {
                data_dir: data_dir.clone(),
                keyring_file: kr_file.clone(),
                treasury_file: secrets_dir.join("missing_treasury.json"),
                backend: DaemonBackend::Testnet,
                rpc_url: None,
                dry_run: true,
                recycle_buffer_xrp: DEFAULT_RECYCLE_BUFFER_XRP,
            },
            &mut Vec::new(),
        )
        .err()
        .unwrap_or_else(|| panic!("expected missing testnet treasury error"));
        let cleanup_se = cleanup_missing_tr.to_structured_error();
        assert_eq!(cleanup_se.code, "STEWARD_STORAGE");
        assert!(cleanup_se.hint.contains("--treasury-file"));
        assert!(cleanup_se.hint.contains("preflight"));
        assert!(!cleanup_se.hint.contains("SQLite WAL"));

        // 4. F-8c52a680: exhausted TransientPollRetryPolicy in run_serve_with_client wraps with
        //    attempt/max_attempts + status/preflight/reconcile hint while preserving code & retryable.
        let treasury = must(StandAloneAccount::generate_ed25519(), "treasury");
        let node = ScriptedXrplNode::new_testnet_mode(treasury.address());
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX + 12 - 600) - XRPL_RIPPLE_EPOCH_UNIX);
        let testnet = must(
            Testnet::with_transport(node, "https://s.altnet", "https://faucet"),
            "testnet",
        );
        let ledger_client = TestnetLedgerClient::with_config(
            &testnet,
            must(treasury.clone_ed25519(), "clone treasury"),
            SubmitPolicy {
                poll_interval: Duration::ZERO,
                max_polls_per_attempt: 4,
                ..SubmitPolicy::default()
            },
            TestnetFundingConfig {
                close_time_poll_interval: Duration::ZERO,
                close_time_max_polls: 4,
                ..TestnetFundingConfig::default()
            },
        );
        let missing_treasury_err = resolve_testnet_treasury_account(
            &testnet,
            &UreqFaucetTransport::new(),
            &ServeConfig {
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                backend: DaemonBackend::Testnet,
                rpc_url: None,
                table_id: 4198,
                seats: 4,
                human_seats: vec![0, 1],
                preset: TurnPacePreset::LiveClub,
                clock_scale: 1,
                layout_seed: 17,
                data_dir: data_dir.clone(),
                keyring_file: kr_file.clone(),
                treasury_file: secrets_dir.join("missing_prewarm0_treasury.json"),
                auto_prewarm_xrp: 0,
                max_turns: None,
                stop_file: None,
            },
        )
        .err()
        .unwrap_or_else(|| panic!("expected missing treasury error for auto-prewarm=0"));
        let missing_tr_se = missing_treasury_err.to_structured_error();
        assert_eq!(missing_tr_se.code, "STEWARD_STORAGE");
        assert!(missing_tr_se.hint.contains("preflight"));
        assert!(missing_tr_se.hint.contains("--auto-prewarm-xrp=0"));
        assert!(!missing_tr_se.hint.contains("SQLite WAL"));

        let probe = must(TcpListener::bind(("127.0.0.1", 0)), "port");
        let port = must(probe.local_addr(), "port").port();
        drop(probe);
        let url = format!("http://127.0.0.1:{port}");
        let serve_data = tmp.path().join("serve_exhaust");
        let serve_kr = secrets_dir.join("serve_kr.json");
        let serve_tr = secrets_dir.join("serve_tr.json");
        let serve_cfg = ServeConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            backend: DaemonBackend::Testnet,
            rpc_url: None,
            table_id: 4199,
            seats: 4,
            human_seats: vec![0, 1],
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            layout_seed: 19,
            data_dir: serve_data,
            keyring_file: serve_kr,
            treasury_file: serve_tr,
            auto_prewarm_xrp: 400,
            max_turns: Some(1),
            stop_file: None,
        };
        let client_dir = tmp.path().join("exhaust_clients");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let driver = std::thread::spawn(move || {
            let _guard = StopOnDrop(stop_bg);
            let dl = Instant::now() + Duration::from_secs(15);
            while Instant::now() < dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 2,
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let cli = must(
                GameTableLoopbackClient::connect_loopback(&url),
                "connect cli",
            );
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let id = if s < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                must(cli.join_seat(&mut ks, TableId(4199), s, id), "join");
            }
            for s in 0..4_u8 {
                let mut ks = must(LocalKeyStore::open(&client_dir.join(format!("s{s}"))), "ks");
                let _ = cli.submit_turn_bundle(
                    &mut ks,
                    TableId(4199),
                    1,
                    s,
                    SealedOrderBundle::default(),
                );
            }
            let done_dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < done_dl {
                if run_healthcheck(&HealthcheckConfig {
                    url: url.clone(),
                    retries: 1,
                    retry_delay_ms: 0,
                    timeout_secs: 1,
                })
                .is_err()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let exhausted_err = run_serve_with_client_and_policy(
            &ledger_client,
            &serve_cfg,
            |_| {
                Err(StewardError::DrandRelayFailed(
                    "persistent relay outage sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r".to_owned(),
                ))
            },
            Some(&stop),
            &mut Vec::new(),
            Some(TransientPollRetryPolicy {
                max_attempts: 2,
                max_delay_ms: 0,
            }),
        )
        .err()
        .unwrap_or_else(|| panic!("expected retry-budget exhaustion error"));
        must(driver.join().map_err(|_| "driver panicked"), "driver join");
        assert_eq!(exhausted_err.code(), "STEWARD_DRAND_RELAY");
        assert!(exhausted_err.is_transient());
        let exh_se = exhausted_err.to_structured_error();
        assert!(exh_se.message.contains("2/2"));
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
