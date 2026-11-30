//! Phase 4a Live Public XRPL Testnet Qualification Drill Harness (`Drills 0, A, B, C`).
//!
//! Runs against **public XRPL Testnet (`network_id == 1`)** and live League of Entropy
//! **`drand quicknet`** relays ONLY (public Testnet faucet only). Never writes XRPL seeds, private keys, or
//! local home directory paths to receipts, SQLite, or stdout.
//!
//! # Usage
//! ```text
//! cargo run -p league-steward --example testnet_qualification_drills --locked -- --drill 0
//! cargo run -p league-steward --example testnet_qualification_drills --locked -- --drill a
//! cargo run -p league-steward --example testnet_qualification_drills --locked -- --drill b
//! cargo run -p league-steward --example testnet_qualification_drills --locked -- --drill c
//! cargo run -p league-steward --example testnet_qualification_drills --locked -- --drill all
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use league_core::{
    AssetId, CheckProposal, CouncilPlatform, DRAND_QUICKNET_GENESIS_UNIX, DrandBeaconAuthStatus,
    DrandSchedule, EscrowFinishUnlock, EscrowProposal, OrderReveal, PreimageSecret, RevealSalt,
    SealedOrderBundle, SeasonReplayLog, Seat, SeatIdentity, TableId, TableSpec, Turn, UNIT_SCALE,
    XRPL_RIPPLE_EPOCH_UNIX, compute_order_commitment, compute_preimage_condition, replay_season,
    verify_drand_quicknet_anchored_beacon,
};
use league_ledger::client::{Testnet, Ureq};
use league_ledger::{TESTNET_FAUCET, TESTNET_NETWORK_ID, TESTNET_RPC_ENDPOINTS};
use league_relay::{
    LocalKeyStore, REMOTE_JOIN_DOMAIN_TAG, REMOTE_MARKET_ACTION_DOMAIN_TAG,
    REMOTE_TURN_BUNDLE_DOMAIN_TAG, SignedJoinRequest, SignedMarketActionRequest,
    SignedTurnSubmissionRequest, TuiScriptOp, TuiScriptSpec, UnsignedWhisperEnvelope,
    remote_join_signing_bytes, remote_market_action_signing_bytes,
    remote_turn_bundle_signing_bytes, write_tui_script_file,
};
use league_seat_types::{
    ConverterRunOrder, IntentHeader, MarketAction, OfferProposal, OfferSide, RegentTimeoutRecord,
    TurnPacePreset,
};
use league_standalone::client::StandAloneAccount;
use league_steward::{
    AccountLinesBalanceSnapshot, BatchEnvelopeParams, CleanupCredentialTarget,
    CleanupDelegationTarget, CleanupEscrowTarget, DEFAULT_BASE_RESERVE_DROPS,
    DEFAULT_OWNER_RESERVE_DROPS, DEFAULT_RECYCLE_BUFFER_DROPS, DROPS_PER_XRP, DrandHttpTransport,
    DrandQuicknetClient, FeeSnapshot, GameTableSteward, PinnedLedgerRecordKind, PinnedLedgerRow,
    ReconcileOutcome, ReconcileRequest, SeasonCleanupPlan, SeasonCleanupReport,
    SeatBalanceExpectation, SeqOrTicket, StewardError, StewardKeyRing, StewardLedgerClient,
    StewardLoopbackServer, StewardReservePool, StewardStore, StewardTableConfig,
    StewardTableCoordinator, SubmitPolicy, TableClockPhase, TestnetFundingConfig,
    TestnetLedgerClient, TestnetSubmitter, TicketPool, TreasuryPrewarmPolicy,
    TreasuryPrewarmReport, TxIntentStatus, TxIntentTickets, UreqDrandTransport,
    UreqFaucetTransport, WipeProbeInput, WipeSignal, XrplRpcClient, XrplTxIntentRow,
    compute_scaled_fee_drops, compute_sweepable_xrp_drops, default_drand_quicknet_relays,
    detect_ledger_wipe, execute_three_wave_cleanup, load_ephemeral_treasury,
    parse_and_verify_drand_wire_json, payment_iou_json, pre_step_snapshot_key,
    prepare_batch_all_or_nothing_for_network, prewarm_testnet_treasury, reconcile_on_startup,
    resolve_drand_ledger_anchor, save_ephemeral_treasury, validate_treasury_file_outside_dirs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xrpl::constants::CryptoAlgorithm;
use xrpl::wallet::Wallet;

type Res<T> = Result<T, Box<dyn Error>>;

const DEFAULT_RECEIPT_DIR: &str = "docs/receipts/phase4a-testnet-qualification-2026-11-30";
const DEFAULT_TREASURY_FILENAME: &str = "ml-phase4a-testnet-treasury.json";
const DEFAULT_TARGET_TREASURY_XRP: u64 = 400;
const PHOENIX_TARGET_MAX_SECS: f64 = 90.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrillSelection {
    Drill0,
    DrillA,
    DrillB,
    DrillC,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliConfig {
    drill: Option<DrillSelection>,
    receipt_dir: PathBuf,
    treasury_file: PathBuf,
    target_treasury_xrp: u64,
    sigkill_worker: bool,
    worker_db: Option<PathBuf>,
    worker_stage: Option<u8>,
    worker_state: Option<PathBuf>,
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Res<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct EphemeralKeyringSeeds {
    steward_seed: String,
    seat_seeds: Vec<String>,
    regent_seeds: Vec<Option<String>>,
}

impl fmt::Debug for EphemeralKeyringSeeds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralKeyringSeeds")
            .field("seat_count", &self.seat_seeds.len())
            .field("keys", &"<redacted>")
            .finish()
    }
}

impl EphemeralKeyringSeeds {
    fn generate(regent_flags: &[bool]) -> Res<(StewardKeyRing, Self)> {
        let gen_seed = || -> Res<String> {
            let wallet = Wallet::create(Some(CryptoAlgorithm::ED25519))
                .map_err(|e| format!("ed25519 wallet generation failed: {e}"))?;
            Ok(wallet.seed.clone())
        };
        let steward_seed = gen_seed()?;
        let mut seat_seeds = Vec::with_capacity(regent_flags.len());
        let mut regent_seeds = Vec::with_capacity(regent_flags.len());
        for &has_regent in regent_flags {
            seat_seeds.push(gen_seed()?);
            if has_regent {
                regent_seeds.push(Some(gen_seed()?));
            } else {
                regent_seeds.push(None);
            }
        }
        let seeds = Self {
            steward_seed,
            seat_seeds,
            regent_seeds,
        };
        let keyring = seeds.to_keyring()?;
        Ok((keyring, seeds))
    }

    fn to_keyring(&self) -> Res<StewardKeyRing> {
        let steward_account = StandAloneAccount::from_ed25519_seed(&self.steward_seed)?;
        let mut seat_accounts = Vec::with_capacity(self.seat_seeds.len());
        for seed in &self.seat_seeds {
            seat_accounts.push(StandAloneAccount::from_ed25519_seed(seed)?);
        }
        let mut regent_accounts = Vec::with_capacity(self.regent_seeds.len());
        for seed_opt in &self.regent_seeds {
            regent_accounts.push(match seed_opt {
                Some(seed) => Some(StandAloneAccount::from_ed25519_seed(seed)?),
                None => None,
            });
        }
        Ok(StewardKeyRing {
            steward_account,
            seat_accounts,
            regent_accounts,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct DrillBWorkerState {
    table_id: u64,
    network_id: u32,
    keyring_seeds: EphemeralKeyringSeeds,
    archivist_bytes: Vec<u8>,
    reserve_pool: StewardReservePool,
    boot_ledger_index: u64,
    seat_keystore_dirs: Vec<String>,
    steward_address: String,
    seat_addresses: Vec<String>,
}

fn parse_drill_value(raw: &str) -> Result<DrillSelection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "drill0" | "preflight" => Ok(DrillSelection::Drill0),
        "a" | "drilla" | "smoke" | "smoke-season" => Ok(DrillSelection::DrillA),
        "b" | "drillb" | "sigkill" | "sigkill-wal" => Ok(DrillSelection::DrillB),
        "c" | "drillc" | "phoenix" | "phoenix-cleanup" => Ok(DrillSelection::DrillC),
        "all" => Ok(DrillSelection::All),
        other => Err(format!(
            "unknown --drill value `{other}` (expected 0|a|b|c|all)"
        )),
    }
}

fn parse_cli_args<I>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut drill: Option<DrillSelection> = None;
    let mut receipt_dir = PathBuf::from(DEFAULT_RECEIPT_DIR);
    let mut treasury_file = std::env::temp_dir().join(DEFAULT_TREASURY_FILENAME);
    let mut target_treasury_xrp = DEFAULT_TARGET_TREASURY_XRP;
    let mut sigkill_worker = false;
    let mut worker_db: Option<PathBuf> = None;
    let mut worker_stage: Option<u8> = None;
    let mut worker_state: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--drill" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--drill requires a value (0|a|b|c|all)".to_owned())?;
                drill = Some(parse_drill_value(&val)?);
            }
            "--receipt-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--receipt-dir requires a path".to_owned())?;
                receipt_dir = PathBuf::from(val);
            }
            "--treasury-file" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--treasury-file requires a path".to_owned())?;
                treasury_file = PathBuf::from(val);
            }
            "--target-treasury-xrp" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--target-treasury-xrp requires an integer".to_owned())?;
                target_treasury_xrp = val
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --target-treasury-xrp `{val}`: {e}"))?;
                if target_treasury_xrp < 50 {
                    return Err("--target-treasury-xrp must be >= 50".to_owned());
                }
            }
            "--sigkill-worker" => {
                sigkill_worker = true;
            }
            "--worker-db" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--worker-db requires a path".to_owned())?;
                worker_db = Some(PathBuf::from(val));
            }
            "--worker-stage" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--worker-stage requires 1|2|3".to_owned())?;
                let stage = val
                    .parse::<u8>()
                    .map_err(|e| format!("invalid --worker-stage `{val}`: {e}"))?;
                if !matches!(stage, 1..=3) {
                    return Err(format!("--worker-stage must be 1, 2, or 3, got {stage}"));
                }
                worker_stage = Some(stage);
            }
            "--worker-state" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--worker-state requires a path".to_owned())?;
                worker_state = Some(PathBuf::from(val));
            }
            "--help" | "-h" => {
                return Err(
                    "Usage: testnet_qualification_drills --drill <0|a|b|c|all> [--receipt-dir <dir>] [--treasury-file <path>] [--target-treasury-xrp <u64>]"
                        .to_owned(),
                );
            }
            other => return Err(format!("unrecognized argument `{other}`")),
        }
    }

    if sigkill_worker {
        if worker_db.is_none() || worker_stage.is_none() || worker_state.is_none() {
            return Err(
                "--sigkill-worker requires --worker-db, --worker-stage, and --worker-state"
                    .to_owned(),
            );
        }
    } else if drill.is_none() {
        return Err("missing required --drill <0|a|b|c|all>".to_owned());
    }

    Ok(CliConfig {
        drill,
        receipt_dir,
        treasury_file,
        target_treasury_xrp,
        sigkill_worker,
        worker_db,
        worker_stage,
        worker_state,
    })
}

fn repo_root_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_no_secret_or_home_leak(content: &str, label: &str) -> Result<(), String> {
    if content.contains("\"sEd") || content.contains(": \"sEd") {
        return Err(format!(
            "refusing to write {label}: detected XRPL Ed25519 seed prefix"
        ));
    }
    for env_key in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(env_key)
            && home.len() >= 4
        {
            let norm_fwd = home.replace('\\', "/");
            if content.contains(&home) || content.contains(&norm_fwd) {
                return Err(format!(
                    "refusing to write {label}: detected local home path from {env_key}"
                ));
            }
        }
    }
    Ok(())
}

fn write_receipt_json(receipt_dir: &Path, filename: &str, payload: &Value) -> Res<PathBuf> {
    let raw_dir = receipt_dir.join("raw");
    std::fs::create_dir_all(&raw_dir)?;
    let out_path = raw_dir.join(filename);
    let mut text = serde_json::to_string_pretty(payload)?;
    text.push('\n');
    check_no_secret_or_home_leak(&text, filename)?;
    std::fs::write(&out_path, text.as_bytes())?;
    Ok(out_path)
}

fn write_receipt_bytes(receipt_dir: &Path, filename: &str, bytes: &[u8]) -> Res<PathBuf> {
    let raw_dir = receipt_dir.join("raw");
    std::fs::create_dir_all(&raw_dir)?;
    let out_path = raw_dir.join(filename);
    let text = String::from_utf8_lossy(bytes);
    check_no_secret_or_home_leak(&text, filename)?;
    std::fs::write(&out_path, bytes)?;
    Ok(out_path)
}

fn forbidden_treasury_dirs(receipt_dir: &Path) -> Vec<PathBuf> {
    let repo_root = repo_root_dir();
    let abs_receipt = if receipt_dir.is_absolute() {
        receipt_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| repo_root.clone())
            .join(receipt_dir)
    };
    vec![repo_root, abs_receipt]
}

fn ensure_treasury_ready(
    testnet: &Testnet<Ureq>,
    cfg: &CliConfig,
    min_target_xrp: u64,
) -> Res<(StandAloneAccount, TreasuryPrewarmReport)> {
    let forbidden = forbidden_treasury_dirs(&cfg.receipt_dir);
    let forbidden_refs: Vec<&Path> = forbidden.iter().map(PathBuf::as_path).collect();
    validate_treasury_file_outside_dirs(&cfg.treasury_file, &forbidden_refs)?;

    let existing = load_ephemeral_treasury(&cfg.treasury_file, &forbidden_refs)?;
    let target_xrp = cfg.target_treasury_xrp.max(min_target_xrp);
    let policy = TreasuryPrewarmPolicy {
        target_xrp_drops: target_xrp.saturating_mul(DROPS_PER_XRP),
        ..TreasuryPrewarmPolicy::default()
    };
    let faucet = UreqFaucetTransport::new();
    let (treasury_key, report) =
        prewarm_testnet_treasury(testnet, &faucet, SubmitPolicy::default(), existing, &policy)?;
    save_ephemeral_treasury(&cfg.treasury_file, &forbidden_refs, &treasury_key)?;
    Ok((treasury_key.clone_account()?, report))
}

fn find_or_build_bin(repo_root: &Path, pkg: &str, bin: &str) -> Res<PathBuf> {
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
                return Ok(candidate);
            }
        }
    }
    let direct = repo_root.join("target").join("debug").join(&exe);
    if direct.is_file() {
        return Ok(direct);
    }
    let helper_dir = repo_root.join("target").join("helper-bins");
    let helper_bin = helper_dir.join("debug").join(&exe);
    let out = Command::new("cargo")
        .args(["build", "--manifest-path"])
        .arg(repo_root.join("Cargo.toml"))
        .args(["-p", pkg, "--bin", bin, "--locked"])
        .env("CARGO_TARGET_DIR", &helper_dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "failed building {bin}: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(helper_bin)
}

fn fetch_all_account_objects(client: &dyn XrplRpcClient, address: &str) -> Res<Vec<Value>> {
    let mut out = Vec::new();
    let mut marker: Option<Value> = None;
    for _ in 0..32 {
        let mut params = json!({
            "account": address,
            "ledger_index": "validated",
            "limit": 200
        });
        if let Some(m) = marker.take() {
            params["marker"] = m;
        }
        let reply = client.rpc_call("account_objects", params)?;
        if let Some(arr) = reply.get("account_objects").and_then(Value::as_array) {
            out.extend(arr.iter().cloned());
        }
        match reply.get("marker") {
            Some(m) if !m.is_null() => marker = Some(m.clone()),
            _ => break,
        }
    }
    Ok(out)
}

fn resolve_escrow_offer_sequence(client: &dyn XrplRpcClient, prev_tx_hash: &str) -> Option<u32> {
    let tx = client.lookup_tx(prev_tx_hash).ok()?;
    let tx_obj = tx.get("tx_json").or_else(|| tx.get("tx")).unwrap_or(&tx);
    let seq = tx_obj
        .get("Sequence")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if seq > 0 {
        return Some(seq);
    }
    tx_obj
        .get("TicketSequence")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
}

fn build_live_cleanup_plan(
    client: &dyn XrplRpcClient,
    steward_address: &str,
    seat_accounts: &[StandAloneAccount],
    regent_accounts: &[Option<StandAloneAccount>],
    treasury_address: &str,
) -> Res<SeasonCleanupPlan> {
    let mut plan = SeasonCleanupPlan::new(treasury_address);
    let mut seen_escrows = BTreeSet::<(String, u32)>::new();
    let mut seen_checks = BTreeSet::<String>::new();
    let mut seen_creds = BTreeSet::<(String, String)>::new();
    let mut seen_oracles = BTreeSet::<u32>::new();
    let mut seen_domains = BTreeSet::<String>::new();

    let mut inspected_addresses = vec![steward_address.to_owned()];
    for seat in seat_accounts {
        inspected_addresses.push(seat.address().to_owned());
    }

    let now_ripple_close = client
        .rpc_call(
            "ledger",
            json!({
                "ledger_index": "validated",
                "transactions": false,
                "expand": false
            }),
        )
        .ok()
        .and_then(|r| {
            r.get("ledger")
                .and_then(|l| l.get("close_time"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);

    for addr in inspected_addresses {
        let objects = match fetch_all_account_objects(client, &addr) {
            Ok(objs) => objs,
            Err(_) => continue,
        };
        for obj in objects {
            let entry_type = obj
                .get("LedgerEntryType")
                .and_then(Value::as_str)
                .unwrap_or("");
            match entry_type {
                "Escrow" => {
                    let cancel_after = obj.get("CancelAfter").and_then(Value::as_u64).unwrap_or(0);
                    // Only attempt EscrowCancel once CancelAfter has strictly elapsed on-ledger.
                    if cancel_after > 0 && now_ripple_close <= cancel_after {
                        continue;
                    }
                    let owner = obj
                        .get("Account")
                        .and_then(Value::as_str)
                        .unwrap_or(&addr)
                        .to_owned();
                    if let Some(prev_hash) = obj.get("PreviousTxnID").and_then(Value::as_str)
                        && let Some(offer_seq) = resolve_escrow_offer_sequence(client, prev_hash)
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
    Ok(plan)
}

fn sweep_steward_excess_xrp(
    client: &dyn XrplRpcClient,
    submitter: &TestnetSubmitter,
    steward: &StandAloneAccount,
    treasury_address: &str,
) -> Res<u64> {
    if steward.address() == treasury_address {
        return Ok(0);
    }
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
    let fee_buffer = 500_u64;
    let sweepable = compute_sweepable_xrp_drops(
        balance_drops,
        owner_count,
        DEFAULT_BASE_RESERVE_DROPS,
        DEFAULT_OWNER_RESERVE_DROPS,
        DEFAULT_RECYCLE_BUFFER_DROPS,
        fee_buffer,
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
    let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, false)?;
    if receipt.engine_result == "tesSUCCESS" {
        Ok(sweepable)
    } else {
        Ok(0)
    }
}

fn cleanup_table_and_reclaim_xrp(
    ledger_client: &TestnetLedgerClient<'_, Ureq>,
    keyring: &StewardKeyRing,
) -> Res<(SeasonCleanupReport, u64)> {
    let treasury_addr = ledger_client.treasury().address().to_owned();
    let plan = build_live_cleanup_plan(
        ledger_client,
        keyring.steward_account.address(),
        &keyring.seat_accounts,
        &keyring.regent_accounts,
        &treasury_addr,
    )?;
    let submitter = TestnetSubmitter::new(SubmitPolicy::default());
    let report = execute_three_wave_cleanup(
        ledger_client,
        &submitter,
        &keyring.steward_account,
        &keyring.seat_accounts,
        &keyring.regent_accounts,
        &plan,
    )?;
    if report.account_deletes_submitted != 0 {
        return Err(format!(
            "cleanup invariant violated: account_deletes_submitted = {}",
            report.account_deletes_submitted
        )
        .into());
    }
    let steward_swept = sweep_steward_excess_xrp(
        ledger_client,
        &submitter,
        &keyring.steward_account,
        &treasury_addr,
    )?;
    Ok((report, steward_swept))
}

fn find_recent_validated_tx_hash(testnet: &Testnet<Ureq>) -> Res<String> {
    let status = testnet.validated_ledger_status()?;
    for offset in 0..8_u64 {
        let seq = status.validated_seq.saturating_sub(offset);
        let reply = testnet.call(
            "ledger",
            json!({
                "ledger_index": seq,
                "transactions": true,
                "expand": false
            }),
        )?;
        if let Some(txs) = reply
            .get("ledger")
            .and_then(|l| l.get("transactions"))
            .and_then(Value::as_array)
            && let Some(first) = txs.first().and_then(Value::as_str)
        {
            return Ok(first.to_owned());
        }
    }
    Err("could not locate a recent validated tx hash on public Testnet".into())
}

fn build_accelerated_table_spec(
    table_id: TableId,
    layout_seed: u64,
    human_seats: &[u8],
    force_turn24_close: bool,
) -> Res<(TableSpec, league_core::SealedMandateDeal)> {
    let now = now_unix_secs();
    // Anchor 360 seconds in the past so every turn 1..=24 (6s period = 144s span) maps to a real
    // current-day published drand quicknet round without waiting for future publication.
    let turn_1_close_unix = now
        .saturating_sub(360)
        .max(DRAND_QUICKNET_GENESIS_UNIX + 60);
    let schedule = DrandSchedule {
        turn_1_close_unix,
        turn_period_secs: 6,
    };
    let (mut spec, deal) =
        TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, layout_seed, schedule)?;
    if force_turn24_close {
        spec.closing_hazard_bps = [10_000; 8];
    }
    for (idx, seat) in spec.seats.iter_mut().enumerate() {
        seat.initial_cred = 100 * UNIT_SCALE;
        if human_seats.contains(&(idx as u8)) {
            seat.identity = SeatIdentity::Human;
        } else {
            seat.identity = SeatIdentity::AiSyndicate;
        }
    }
    Ok((spec, deal))
}

fn run_drill_0(cfg: &CliConfig) -> Res<()> {
    eprintln!("[Drill 0] Connecting to public XRPL Testnet failover pool...");
    let testnet = Testnet::connect_failover()?;
    let primary_status = testnet.validated_ledger_status()?;
    let amendments = testnet.verify_required_amendments()?;
    eprintln!(
        "[Drill 0] Primary verified: network_id={}, validated_seq={}, complete_ledgers={}, amendments={}",
        TESTNET_NETWORK_ID,
        primary_status.validated_seq,
        primary_status.complete_ledgers,
        amendments.verified_enabled.len()
    );

    eprintln!(
        "[Drill 0] Pre-warming Master Treasury to >= {} XRP...",
        cfg.target_treasury_xrp
    );
    let (treasury_acc, prewarm_report) =
        ensure_treasury_ready(&testnet, cfg, cfg.target_treasury_xrp)?;
    eprintln!(
        "[Drill 0] Master Treasury {} ready: {} drops ({:.2} XRP), donors_swept={}",
        treasury_acc.address(),
        prewarm_report.final_balance_drops,
        prewarm_report.final_balance_drops as f64 / DROPS_PER_XRP as f64,
        prewarm_report.donors_swept
    );

    let probe_tx_hash = find_recent_validated_tx_hash(&testnet)?;

    let mut endpoint_probes = Vec::new();
    for &url in TESTNET_RPC_ENDPOINTS {
        let t0 = Instant::now();
        let probe = match Testnet::with_transport(Ureq, url, TESTNET_FAUCET) {
            Ok(ep) => {
                let info = ep.call("server_info", json!({}))?;
                let vstatus = ep.validated_ledger_status()?;
                let tx_ok = ep
                    .call(
                        "tx",
                        json!({ "transaction": probe_tx_hash, "binary": false }),
                    )
                    .ok()
                    .and_then(|r| r.get("validated").and_then(Value::as_bool))
                    .unwrap_or(false);
                json!({
                    "url": url,
                    "reachable": true,
                    "network_id": info["info"]["network_id"],
                    "build_version": info["info"]["build_version"],
                    "validated_ledger_seq": vstatus.validated_seq,
                    "complete_ledgers": vstatus.complete_ledgers,
                    "reserve_base_xrp": vstatus.reserve_base_xrp,
                    "reserve_inc_xrp": vstatus.reserve_inc_xrp,
                    "tx_lookup_hash": probe_tx_hash,
                    "tx_lookup_validated": tx_ok,
                    "latency_ms": t0.elapsed().as_millis()
                })
            }
            Err(err) => json!({
                "url": url,
                "reachable": false,
                "error": err.to_string(),
                "latency_ms": t0.elapsed().as_millis()
            }),
        };
        endpoint_probes.push(probe);
    }

    let latest_round = now_unix_secs()
        .saturating_sub(DRAND_QUICKNET_GENESIS_UNIX)
        .saturating_div(3)
        .saturating_sub(2)
        .max(1);
    let drand_transport = UreqDrandTransport::new();
    let mut drand_probes = Vec::new();
    let mut drand_v2_ok = false;
    let mut drand_v1_ok = false;
    for relay in default_drand_quicknet_relays() {
        let t0 = Instant::now();
        let url = relay.quicknet_round_url(latest_round);
        let probe = match drand_transport.get(&url, Duration::from_secs(5)) {
            Ok(resp) if resp.status == 200 => {
                match parse_and_verify_drand_wire_json(latest_round, &resp.body) {
                    Ok((sig, beacon)) => {
                        match relay.api_version {
                            league_steward::DrandApiVersion::V2 => drand_v2_ok = true,
                            league_steward::DrandApiVersion::V1 => drand_v1_ok = true,
                        }
                        json!({
                            "base_url": relay.base_url,
                            "api_version": relay.api_version.to_string(),
                            "round": latest_round,
                            "http_status": resp.status,
                            "authenticated": true,
                            "signature_hex_len": sig.len() * 2,
                            "turn_beacon_hex": hex::encode(beacon),
                            "latency_ms": t0.elapsed().as_millis()
                        })
                    }
                    Err(reason) => json!({
                        "base_url": relay.base_url,
                        "api_version": relay.api_version.to_string(),
                        "round": latest_round,
                        "http_status": resp.status,
                        "authenticated": false,
                        "error": reason,
                        "latency_ms": t0.elapsed().as_millis()
                    }),
                }
            }
            Ok(resp) => json!({
                "base_url": relay.base_url,
                "api_version": relay.api_version.to_string(),
                "round": latest_round,
                "http_status": resp.status,
                "authenticated": false,
                "latency_ms": t0.elapsed().as_millis()
            }),
            Err(err) => json!({
                "base_url": relay.base_url,
                "api_version": relay.api_version.to_string(),
                "round": latest_round,
                "authenticated": false,
                "error": err,
                "latency_ms": t0.elapsed().as_millis()
            }),
        };
        drand_probes.push(probe);
    }
    if !drand_v2_ok || !drand_v1_ok {
        return Err(format!(
            "drand quicknet multi-relay preflight failed: v2_ok={drand_v2_ok}, v1_ok={drand_v1_ok}"
        )
        .into());
    }

    let receipt = json!({
        "drill": "drill0-preflight",
        "timestamp_unix": now_unix_secs(),
        "network_id": TESTNET_NETWORK_ID,
        "primary_validated_ledger_seq": primary_status.validated_seq,
        "primary_complete_ledgers": primary_status.complete_ledgers,
        "amendments_verified_enabled": amendments.verified_enabled,
        "retired_core_features_reported_false": amendments.retired_core_reported_false,
        "rpc_endpoint_probes": endpoint_probes,
        "drand_quicknet_round_probed": latest_round,
        "drand_relay_probes": drand_probes,
        "treasury": {
            "address": prewarm_report.treasury_address,
            "reused_existing_treasury": prewarm_report.reused_existing_treasury,
            "initial_balance_drops": prewarm_report.initial_balance_drops,
            "final_balance_drops": prewarm_report.final_balance_drops,
            "final_balance_xrp": prewarm_report.final_balance_drops as f64 / DROPS_PER_XRP as f64,
            "faucet_calls": prewarm_report.faucet_calls,
            "rate_limit_retries": prewarm_report.rate_limit_retries,
            "donors_swept": prewarm_report.donors_swept,
            "donor_swept_drops": prewarm_report.donor_swept_drops,
        },
        "status": "PASS"
    });
    let path = write_receipt_json(&cfg.receipt_dir, "drill0-preflight.json", &receipt)?;
    println!("DRILL0_PASS: {}", path.display());
    Ok(())
}

fn run_drill_a(cfg: &CliConfig) -> Res<()> {
    let drill_start = Instant::now();
    let repo_root = repo_root_dir();
    let tui_bin = find_or_build_bin(&repo_root, "league-tui", "league-tui")?;
    let relay_bin = find_or_build_bin(&repo_root, "league-relay", "league-relay")?;

    let testnet = Testnet::connect_failover()?;
    let (treasury_acc, _) = ensure_treasury_ready(&testnet, cfg, 250)?;
    let treasury_before_drops = TestnetLedgerClient::new(&testnet, treasury_acc.clone_ed25519()?)
        .treasury_balance_drops()?;
    let ledger_client = TestnetLedgerClient::with_config(
        &testnet,
        treasury_acc,
        SubmitPolicy {
            poll_interval: Duration::from_millis(500),
            max_polls_per_attempt: 60,
            ..SubmitPolicy::default()
        },
        TestnetFundingConfig::default(),
    );

    let table_id = TableId(4041);
    let (spec, deal) = build_accelerated_table_spec(table_id, 42, &[0, 1], true)?;
    eprintln!("[Drill A] Bootstrapping 4-seat live Testnet table (2 Human + 2 AI, 24 turns)...");
    let boot_t0 = Instant::now();
    let steward = GameTableSteward::bootstrap(&ledger_client, spec, 42, deal)?;
    let boot_secs = boot_t0.elapsed().as_secs_f64();
    let table_keyring = steward.keyring_clone()?;
    eprintln!(
        "[Drill A] Table bootstrapped in {boot_secs:.1}s (steward={}, domain={})",
        steward.steward_account().address(),
        steward.table_domain_id()
    );

    // Resolve and verify a real live `[L_last ..= L_anchor]` consensus anchor against live Testnet
    // ledger headers + live drand quicknet BLS12-381 verification.
    let (cur_seq, cur_ripple) = ledger_client.validated_close_time()?;
    let cur_unix = cur_ripple.saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
    let anchor_start_seq = cur_seq.saturating_sub(15).max(1);
    let start_header =
        league_steward::fetch_validated_ledger_header_rpc(&ledger_client, anchor_start_seq)?;
    let start_unix = start_header.close_time_unix()?;
    let anchor_commit_close_unix = if cur_unix > start_unix + 1 {
        start_unix + (cur_unix - start_unix) / 2
    } else {
        start_unix
    };
    let anchor_proof = resolve_drand_ledger_anchor(
        &ledger_client,
        anchor_commit_close_unix,
        anchor_start_seq,
        24,
    )?;
    let live_drand = DrandQuicknetClient::live();
    let anchored_beacon = live_drand.fetch_anchored_beacon(&anchor_proof)?;
    let DrandBeaconAuthStatus::Authenticated = verify_drand_quicknet_anchored_beacon(
        &anchor_proof,
        Turn(1),
        anchored_beacon.round,
        &anchored_beacon.signature,
        anchored_beacon.turn_beacon,
    )?;
    let l_last_index = anchor_proof.headers.first().map_or(0, |h| h.ledger_index);
    let l_anchor_index = anchor_proof.headers.last().map_or(0, |h| h.ledger_index);
    eprintln!(
        "[Drill A] Live [L_last..=L_anchor] verified: [{}..={}], round={}, relay={} ({})",
        l_last_index,
        l_anchor_index,
        anchored_beacon.round,
        anchored_beacon.source_relay,
        anchored_beacon.source_api_version
    );

    let temp_dir = TempDirGuard::create("ml_drilla_testnet")?;
    let db_path = temp_dir.path().join("drilla.sqlite3");
    let store = StewardStore::open(&db_path)?;

    let beacon_log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let beacon_log_cb = Arc::clone(&beacon_log);
    let beacon_provider = move |round: u64| -> Result<Vec<u8>, StewardError> {
        let client = DrandQuicknetClient::live();
        let proof = client.fetch_round(round)?;
        if let Ok(mut guard) = beacon_log_cb.lock() {
            guard.push(json!({
                "round": proof.round,
                "source_relay": proof.source_relay,
                "api_version": proof.source_api_version.to_string(),
                "attempts": proof.attempts,
                "turn_beacon_hex": hex::encode(proof.turn_beacon)
            }));
        }
        Ok(proof.signature)
    };

    let coord = StewardTableCoordinator::with_store(
        steward,
        StewardTableConfig {
            network_id: TESTNET_NETWORK_ID,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 36_000,
            commodities: None,
        },
        beacon_provider,
        store,
    )?;
    let mut srv = StewardLoopbackServer::bind_loopback(coord, 0)?;

    let dir0 = temp_dir.path().join("s0");
    let dir1 = temp_dir.path().join("s1");
    let dir2 = temp_dir.path().join("s2");
    let dir3 = temp_dir.path().join("s3");
    for d in [&dir0, &dir1, &dir2, &dir3] {
        std::fs::create_dir_all(d)?;
    }

    let s0_script = temp_dir.path().join("s0.json");
    let s0_frames = temp_dir.path().join("s0_frames.json");
    write_tui_script_file(
        &s0_script,
        &TuiScriptSpec {
            steps: vec![
                TuiScriptOp::Capture {
                    tag: "t1_clock".to_owned(),
                },
                TuiScriptOp::AutoPlayRemoteSeason {
                    skip_turns: Vec::new(),
                    disconnect_after_submit_turn: None,
                    timeout_ms: 2_400_000,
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
    )?;

    let s1_script = temp_dir.path().join("s1.json");
    let s1_frames = temp_dir.path().join("s1_frames.json");
    write_tui_script_file(
        &s1_script,
        &TuiScriptSpec {
            steps: vec![
                TuiScriptOp::AutoPlayRemoteSeason {
                    skip_turns: vec![4],
                    disconnect_after_submit_turn: None,
                    timeout_ms: 2_400_000,
                },
                TuiScriptOp::Capture {
                    tag: "eos_s1".to_owned(),
                },
            ],
        },
    )?;

    let mut c0 = Command::new(&tui_bin)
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
        .arg(&s0_script)
        .arg("--frames-out")
        .arg(&s0_frames)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut c1 = Command::new(&tui_bin)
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
        .spawn()?;

    let mut c2 = Command::new(&relay_bin)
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
        .spawn()?;

    let mut c3 = Command::new(&relay_bin)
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut last_verified_turn = 0_u8;
    let mut per_turn_parity = Vec::<Value>::new();
    let mut t4_timeout_forced = false;
    let deadline = Instant::now() + Duration::from_secs(2_400);

    while Instant::now() < deadline {
        let _ = srv.poll_once()?;
        let active_turn = srv.coordinator().steward().turn();
        while active_turn > last_verified_turn + 1 {
            let settled_turn = last_verified_turn + 1;
            srv.coordinator().steward().assert_account_lines_parity()?;
            eprintln!("[Drill A] Turn {settled_turn}/24 settled & verified 0 milli-unit parity");
            per_turn_parity.push(json!({
                "turn": settled_turn,
                "parity_milli_divergence": 0
            }));
            last_verified_turn = settled_turn;
        }
        if active_turn == 4 && !t4_timeout_forced && srv.coordinator().submitted_seat_count() == 3 {
            let t4_deadline_unix = srv.coordinator().clock_state().t_commit_close_unix;
            let _ = srv
                .coordinator_mut()
                .on_validated_ledger(t4_deadline_unix)?;
            t4_timeout_forced = true;
            eprintln!(
                "[Drill A] Turn 4 Seat 1 timeout triggered -> Standing Regent Delegate executed"
            );
        }

        let mut failed_child: Option<&str> = None;
        for (label, ch) in [
            ("seat0-tui", &mut c0),
            ("seat1-tui", &mut c1),
            ("seat2-relay", &mut c2),
            ("seat3-relay", &mut c3),
        ] {
            if let Some(st) = ch.try_wait()?
                && !st.success()
            {
                failed_child = Some(label);
                break;
            }
        }
        if let Some(bad) = failed_child {
            for ch in [&mut c0, &mut c1, &mut c2, &mut c3] {
                let _ = ch.kill();
            }
            let s0_out = c0.wait_with_output()?;
            let s1_out = c1.wait_with_output()?;
            let s2_out = c2.wait_with_output()?;
            let s3_out = c3.wait_with_output()?;
            let stderr = match bad {
                "seat0-tui" => String::from_utf8_lossy(&s0_out.stderr).into_owned(),
                "seat1-tui" => String::from_utf8_lossy(&s1_out.stderr).into_owned(),
                "seat2-relay" => String::from_utf8_lossy(&s2_out.stderr).into_owned(),
                _ => String::from_utf8_lossy(&s3_out.stderr).into_owned(),
            };
            return Err(format!("{bad} exited early with failure: stderr={stderr}").into());
        }

        let c0_done = c0.try_wait()?.is_some();
        let c1_done = c1.try_wait()?.is_some();
        let c2_done = c2.try_wait()?.is_some();
        let c3_done = c3.try_wait()?.is_some();
        if c0_done && c1_done && c2_done && c3_done && srv.coordinator().completed().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let s0_out = c0.wait_with_output()?;
    let s1_out = c1.wait_with_output()?;
    let s2_out = c2.wait_with_output()?;
    let s3_out = c3.wait_with_output()?;
    for (label, out) in [
        ("seat0-tui", &s0_out),
        ("seat1-tui", &s1_out),
        ("seat2-relay", &s2_out),
        ("seat3-relay", &s3_out),
    ] {
        if !out.status.success() {
            return Err(format!(
                "{label} exited with {}: stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
    }

    srv.coordinator().steward().assert_account_lines_parity()?;
    per_turn_parity.push(json!({
        "turn": 24,
        "parity_milli_divergence": 0
    }));

    let regent_timeouts = srv.coordinator().regent_timeout_turns().to_vec();
    if !regent_timeouts.contains(&RegentTimeoutRecord { turn: 4, seat: 1 }) {
        return Err(format!(
            "Drill A expected Turn 4 Seat 1 Regent timeout, got {regent_timeouts:?}"
        )
        .into());
    }
    let early_turns = srv.coordinator().early_advanced_turns().to_vec();
    let (report, replay_bytes, _eos) = srv
        .coordinator()
        .completed()
        .cloned()
        .ok_or("Drill A season did not complete within deadline")?;
    if report.closed_turn != 24 {
        return Err(format!(
            "Drill A expected closed_turn == 24, got {}",
            report.closed_turn
        )
        .into());
    }

    let parsed_replay = SeasonReplayLog::from_json_slice(&replay_bytes)?;
    let replay_outcome = replay_season(&parsed_replay)?;
    if replay_outcome.drand_beacon_auth_status != Some(DrandBeaconAuthStatus::Authenticated) {
        return Err(format!(
            "Drill A offline replay auth mismatch: {:?}",
            replay_outcome.drand_beacon_auth_status
        )
        .into());
    }
    if replay_outcome.scoreboard != report.scoreboard {
        return Err("Drill A offline replay scoreboard diverged from live Testnet".into());
    }
    let replay_path =
        write_receipt_bytes(&cfg.receipt_dir, "drillA-season.replay.json", &replay_bytes)?;

    drop(srv);

    eprintln!("[Drill A] Executing 3-wave season cleanup & reserve reclamation...");
    let (cleanup_report, steward_swept) =
        cleanup_table_and_reclaim_xrp(&ledger_client, &table_keyring)?;
    let treasury_after_drops = ledger_client.treasury_balance_drops()?;

    let beacons_recorded = beacon_log.lock().map(|g| g.clone()).unwrap_or_default();
    let receipt = json!({
        "drill": "drillA-smoke-season",
        "timestamp_unix": now_unix_secs(),
        "network_id": TESTNET_NETWORK_ID,
        "table_id": table_id.0,
        "elapsed_secs": drill_start.elapsed().as_secs_f64(),
        "bootstrap_secs": boot_secs,
        "steward_address": table_keyring.steward_account.address(),
        "seat_addresses": table_keyring.seat_accounts.iter().map(StandAloneAccount::address).collect::<Vec<_>>(),
        "regent_addresses": table_keyring.regent_accounts.iter().map(|r| r.as_ref().map(StandAloneAccount::address)).collect::<Vec<_>>(),
        "turns_settled": report.closed_turn,
        "total_batches_verified": report.total_batches_verified,
        "total_inner_legs_verified": report.total_inner_legs_verified,
        "early_advanced_turns": early_turns,
        "regent_timeout_turns": regent_timeouts,
        "per_turn_parity_checks": per_turn_parity,
        "drand_ledger_anchor": {
            "l_last_index": l_last_index,
            "l_anchor_index": l_anchor_index,
            "header_chain_len": anchor_proof.headers.len(),
            "target_drand_round": anchored_beacon.round,
            "source_relay": anchored_beacon.source_relay,
            "api_version": anchored_beacon.source_api_version.to_string(),
            "authenticated": true
        },
        "drand_turn_beacons_count": beacons_recorded.len(),
        "drand_turn_beacons": beacons_recorded,
        "offline_replay": {
            "replay_filename": "drillA-season.replay.json",
            "auth_status": "Authenticated",
            "scoreboard_matches_live": true,
            "winner_seat": report.scoreboard.standings.first().map(|s| s.seat)
        },
        "cleanup": {
            "report": cleanup_report,
            "steward_xrp_swept_drops": steward_swept,
            "total_xrp_reclaimed_drops": cleanup_report.xrp_swept_drops.saturating_add(steward_swept),
            "treasury_before_drops": treasury_before_drops,
            "treasury_after_drops": treasury_after_drops
        },
        "status": "PASS"
    });
    let out_path = write_receipt_json(&cfg.receipt_dir, "drillA-smoke-season.json", &receipt)?;
    println!(
        "DRILLA_PASS: {} (replay={})",
        out_path.display(),
        replay_path.display()
    );
    Ok(())
}

fn spawn_and_sigkill_worker(
    exe: &Path,
    stage: u8,
    db_path: &Path,
    state_path: &Path,
    treasury_file: &Path,
    receipt_dir: &Path,
    expected_prefix: &str,
) -> Res<(u32, String, Option<i32>)> {
    let mut child = Command::new(exe)
        .arg("--sigkill-worker")
        .arg("--worker-db")
        .arg(db_path)
        .arg("--worker-stage")
        .arg(stage.to_string())
        .arg("--worker-state")
        .arg(state_path)
        .arg("--treasury-file")
        .arg(treasury_file)
        .arg("--receipt-dir")
        .arg(receipt_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or("failed capturing sigkill worker stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    let mut matched = false;
    loop {
        ready_line.clear();
        let n = reader.read_line(&mut ready_line)?;
        if n == 0 {
            break;
        }
        let trimmed = ready_line.trim();
        if trimmed.starts_with(expected_prefix) {
            matched = true;
            break;
        }
    }
    if !matched {
        let status = child.wait()?;
        return Err(format!(
            "sigkill worker stage {stage} exited early without `{expected_prefix}` (status={status})"
        )
        .into());
    }
    // REAL OS-LEVEL HARD KILL (`TerminateProcess` on Windows / `SIGKILL` on Unix)!
    child.kill()?;
    let exit_status = child.wait()?;
    Ok((pid, ready_line.trim().to_owned(), exit_status.code()))
}

fn read_live_balance_snapshot(
    client: &dyn XrplRpcClient,
    steward_address: &str,
    seat_addresses: &[String],
) -> Res<AccountLinesBalanceSnapshot> {
    let mut seat_balances = BTreeMap::new();
    for (idx, addr) in seat_addresses.iter().enumerate() {
        let lines = client.rpc_call(
            "account_lines",
            json!({
                "account": addr,
                "peer": steward_address,
                "ledger_index": "validated",
                "limit": 400
            }),
        )?;
        let mut map = BTreeMap::new();
        if let Some(arr) = lines.get("lines").and_then(Value::as_array) {
            for line in arr {
                if let (Some(cur), Some(bal)) = (
                    line.get("currency").and_then(Value::as_str),
                    line.get("balance").and_then(Value::as_str),
                ) {
                    let milli = league_steward::parse_iou_milli_exact(bal)?;
                    map.insert(cur.to_owned(), milli);
                }
            }
        }
        seat_balances.insert(
            u8::try_from(idx).unwrap_or(0),
            SeatBalanceExpectation {
                xrpl_address: addr.clone(),
                balances_milli: map,
            },
        );
    }
    Ok(AccountLinesBalanceSnapshot {
        steward_address: steward_address.to_owned(),
        seat_balances,
    })
}

fn run_drill_b_worker(cfg: &CliConfig) -> Res<()> {
    let db_path = cfg.worker_db.as_ref().ok_or("missing --worker-db")?;
    let stage = cfg.worker_stage.ok_or("missing --worker-stage")?;
    let state_path = cfg.worker_state.as_ref().ok_or("missing --worker-state")?;

    let state_raw = std::fs::read(state_path)?;
    let wstate: DrillBWorkerState = serde_json::from_slice(&state_raw)?;
    let testnet = Testnet::connect_failover()?;
    let forbidden = forbidden_treasury_dirs(&cfg.receipt_dir);
    let forbidden_refs: Vec<&Path> = forbidden.iter().map(PathBuf::as_path).collect();
    let treasury_key = load_ephemeral_treasury(&cfg.treasury_file, &forbidden_refs)?
        .ok_or("worker missing prewarmed treasury file")?;
    let treasury = treasury_key.clone_account()?;
    let ledger_client = TestnetLedgerClient::new(&testnet, treasury);
    let keyring = wstate.keyring_seeds.to_keyring()?;
    let table_id = TableId(wstate.table_id);

    let coord_cfg = StewardTableConfig {
        network_id: wstate.network_id,
        preset: TurnPacePreset::SeasonMode,
        clock_scale: 1,
        commodities: None,
    };

    match stage {
        1 => {
            let steward = GameTableSteward::from_archivist_bytes(
                &ledger_client,
                &wstate.archivist_bytes,
                keyring,
                wstate.reserve_pool.clone(),
                wstate.boot_ledger_index,
            )?;
            let store = StewardStore::open(db_path)?;
            let mut coord = StewardTableCoordinator::with_store(
                steward,
                coord_cfg,
                |r| Ok(DrandQuicknetClient::live().fetch_round(r)?.signature),
                store,
            )?;
            let mut stores = Vec::with_capacity(4);
            for dir in &wstate.seat_keystore_dirs {
                stores.push(LocalKeyStore::open(Path::new(dir))?);
            }
            for seat in 0..4_u8 {
                let identity = if seat < 2 {
                    SeatIdentity::Human
                } else {
                    SeatIdentity::AiSyndicate
                };
                let pk_hex = stores[usize::from(seat)].ensure_seat_key(table_id, seat)?;
                let payload = remote_join_signing_bytes(table_id, seat, identity, &pk_hex);
                let sig = stores[usize::from(seat)].sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &payload,
                )?;
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: identity,
                        ed25519_pubkey_hex: pk_hex,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("join seat {seat} failed ({c}): {m}"))?;
            }

            // Record Seat 0 market_seq = 1 and a Tick-1 delivered whisper + Tick-2 queued whisper.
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
            let m_payload = remote_market_action_signing_bytes(table_id, 1, 0, 1, &act)?;
            let m_sig = stores[0].sign_domain_bytes(
                table_id,
                0,
                REMOTE_MARKET_ACTION_DOMAIN_TAG,
                &m_payload,
            )?;
            coord
                .handle_market_action(&SignedMarketActionRequest {
                    table_id,
                    turn: 1,
                    seat: 0,
                    seq: 1,
                    action: act,
                    signature: m_sig,
                })
                .map_err(|(c, m)| format!("market_action failed ({c}): {m}"))?;

            let tick1_unix = coord
                .whisper_tick_schedule()
                .milestone_unix(1)
                .ok_or("missing whisper tick 1")?;
            let w1 = stores[0].sign_whisper(&UnsignedWhisperEnvelope {
                table_id,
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
                untrusted_body: "drillb tick1 whisper".to_owned(),
            })?;
            coord
                .handle_whisper_submit(&serde_json::to_value(&w1)?)
                .map_err(|(c, m)| format!("whisper 1 failed ({c}): {m}"))?;
            let _ = coord.on_validated_ledger(tick1_unix)?;

            let w2 = stores[0].sign_whisper(&UnsignedWhisperEnvelope {
                table_id,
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
                untrusted_body: "drillb tick2 queued whisper".to_owned(),
            })?;
            coord
                .handle_whisper_submit(&serde_json::to_value(&w2)?)
                .map_err(|(c, m)| format!("whisper 2 failed ({c}): {m}"))?;

            // Commit all 4 Turn 1 bundles + effective_t_commit_close_unix WITHOUT calling sweep_turn!
            for seat in 0..4_u8 {
                let bundle = SealedOrderBundle::default();
                let b_payload = remote_turn_bundle_signing_bytes(table_id, 1, seat, &bundle)?;
                let b_sig = stores[usize::from(seat)].sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_TURN_BUNDLE_DOMAIN_TAG,
                    &b_payload,
                )?;
                let ready = coord
                    .accept_turn_bundle_without_settling(&SignedTurnSubmissionRequest {
                        table_id,
                        turn: 1,
                        seat,
                        bundle,
                        signature: b_sig,
                    })
                    .map_err(|(c, m)| format!("accept bundle {seat} ({c}): {m}"))?;
                if ready != (seat == 3) {
                    return Err(
                        format!("unexpected early-advance ready={ready} on seat {seat}").into(),
                    );
                }
            }
            println!("READY_FOR_SIGKILL:1");
            std::io::stdout().flush()?;
        }
        2 => {
            let store = StewardStore::open(db_path)?;
            let pre_snap = read_live_balance_snapshot(
                &ledger_client,
                &wstate.steward_address,
                &wstate.seat_addresses,
            )?;
            let mut clock = store
                .load_table_clock_state()?
                .ok_or("missing table_clock_state in stage 2")?;
            let (head_seq, _) = ledger_client.validated_close_time()?;
            clock.phase = TableClockPhase::Settling;
            clock.last_validated_ledger_index = clock.last_validated_ledger_index.max(head_seq);
            store.save_table_clock_state(&clock)?;

            let mut steward_pool = TicketPool::default();
            steward_pool.refresh_from_ledger(&ledger_client, &wstate.steward_address)?;
            let outer_ticket = steward_pool
                .pop()
                .ok_or("no steward outer ticket available in stage 2")?;
            let inner_t1 = steward_pool
                .pop()
                .ok_or("no steward inner ticket 1 in stage 2")?;
            let inner_t2 = steward_pool
                .pop()
                .ok_or("no steward inner ticket 2 in stage 2")?;

            let cred_currency = league_steward::asset_currency_code(AssetId::Cred)?;
            let inner_legs = vec![
                payment_iou_json(
                    &wstate.steward_address,
                    &wstate.seat_addresses[0],
                    &wstate.steward_address,
                    &cred_currency,
                    UNIT_SCALE,
                )?,
                payment_iou_json(
                    &wstate.steward_address,
                    &wstate.seat_addresses[1],
                    &wstate.steward_address,
                    &cred_currency,
                    UNIT_SCALE,
                )?,
            ];
            let fee_snap = FeeSnapshot {
                open_ledger_fee_drops: ledger_client.fee_drops().unwrap_or(12),
                ..FeeSnapshot::default()
            };
            let fee_drops = compute_scaled_fee_drops(40, &fee_snap, 6, 5);
            let lls =
                u32::try_from(head_seq.saturating_add(10)).map_err(|_| "stage 2 LLS overflow")?;
            let prepared = prepare_batch_all_or_nothing_for_network(
                &keyring.steward_account,
                inner_legs,
                &[],
                &[SeqOrTicket::Ticket(inner_t1), SeqOrTicket::Ticket(inner_t2)],
                BatchEnvelopeParams {
                    network_id: TESTNET_NETWORK_ID,
                    outer_seq_or_ticket: SeqOrTicket::Ticket(outer_ticket),
                    fee_drops,
                    last_ledger_seq: lls,
                },
            )?;

            store.pin_ledger_record(&PinnedLedgerRow {
                record_key: pre_step_snapshot_key(1, 0),
                record_kind: PinnedLedgerRecordKind::PreStepAccountLines,
                turn: 1,
                ledger_index: head_seq,
                payload_json: serde_json::to_string(&pre_snap)?,
            })?;

            // Persist Prepared -> submit live BatchV1_1 -> persist Submitted, then wait for SIGKILL!
            let mut intent = XrplTxIntentRow {
                turn: 1,
                step_idx: 0,
                tx_kind: "Batch".to_owned(),
                tickets: TxIntentTickets {
                    outer_ticket: Some(outer_ticket),
                    inner_tickets: vec![inner_t1, inner_t2],
                },
                precomputed_outer_hash: prepared.outer_hash.clone(),
                inner_hashes: prepared.inner_hashes.clone(),
                candidate_outer_hashes: vec![prepared.outer_hash.clone()],
                reverted_outer_hashes: Vec::new(),
                signed_blob: prepared.outer_blob_hex.clone(),
                submitted_at_ledger_a: head_seq,
                last_ledger_seq: lls,
                fee_drops,
                status: TxIntentStatus::Prepared,
            };
            store.upsert_tx_intent(&intent)?;
            let submit_reply =
                ledger_client.rpc_call("submit", json!({ "tx_blob": prepared.outer_blob_hex }))?;
            let prelim = submit_reply
                .get("engine_result")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if !prelim.starts_with("tes") && prelim != "terQUEUED" {
                return Err(format!("stage 2 live Batch submit rejected: {prelim}").into());
            }
            intent.status = TxIntentStatus::Submitted;
            store.upsert_tx_intent(&intent)?;
            println!("READY_FOR_SIGKILL:2:{}", prepared.outer_hash);
            std::io::stdout().flush()?;
        }
        3 => {
            let store = StewardStore::open(db_path)?;
            let req = ReconcileRequest {
                steward_address: wstate.steward_address.clone(),
                expected_network_id: TESTNET_NETWORK_ID,
                previous_genesis_hash: None,
                preset: TurnPacePreset::SeasonMode,
                expected_post_sweep_balances: None,
                auto_resubmit_in_flight: false,
                season_closes_after_turn: false,
            };
            // Poll reconcile_on_startup until live Testnet validates outer + inner BatchV1_1 hashes
            // and marks step 0 ValidatedSuccess (leaving Step 5 Turn 2 open for post-Kill-#3 recovery).
            let poll_deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let res = reconcile_on_startup(&ledger_client, &store, &req);
                let intents = store.list_tx_intents_for_turn(1)?;
                if let Some(step0) = intents.first()
                    && step0.status == TxIntentStatus::ValidatedSuccess
                {
                    break;
                }
                let outcome = match res {
                    Ok(o) => o,
                    Err(StewardError::Protocol(msg))
                        if msg.contains("Step 5 parity gate requires") =>
                    {
                        break;
                    }
                    Err(err) => return Err(err.into()),
                };
                if Instant::now() >= poll_deadline {
                    return Err(format!(
                        "stage 3 timed out waiting for BatchV1_1 validation (last outcome={outcome:?})"
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            println!("READY_FOR_SIGKILL:3");
            std::io::stdout().flush()?;
        }
        _ => return Err(format!("invalid worker stage {stage}").into()),
    }

    // Block indefinitely until the parent executes real OS Child::kill()!
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_drill_b(cfg: &CliConfig) -> Res<()> {
    let drill_start = Instant::now();
    let testnet = Testnet::connect_failover()?;
    let (treasury_acc, _) = ensure_treasury_ready(&testnet, cfg, 250)?;
    let treasury_before_drops = TestnetLedgerClient::new(&testnet, treasury_acc.clone_ed25519()?)
        .treasury_balance_drops()?;
    let ledger_client = TestnetLedgerClient::with_config(
        &testnet,
        treasury_acc,
        SubmitPolicy {
            poll_interval: Duration::from_millis(500),
            max_polls_per_attempt: 60,
            ..SubmitPolicy::default()
        },
        TestnetFundingConfig::default(),
    );

    let table_id = TableId(4042);
    let (spec, deal) = build_accelerated_table_spec(table_id, 77, &[0, 1], false)?;
    let regent_flags: Vec<bool> = spec.seats.iter().map(|s| s.regent.is_some()).collect();
    let (keyring, keyring_seeds) = EphemeralKeyringSeeds::generate(&regent_flags)?;
    let cleanup_keyring = keyring.try_clone()?;

    eprintln!("[Drill B] Bootstrapping live Testnet table for 3x real OS SIGKILL WAL drill...");
    let steward =
        GameTableSteward::bootstrap_with_keyring(&ledger_client, spec, 77, deal, keyring)?;
    let archivist_bytes = steward.archivist().to_json_bytes()?;
    let reserve_pool = steward.reserve_pool().clone();
    let (boot_ledger_index, _) = ledger_client.validated_close_time()?;
    let steward_address = steward.steward_account().address().to_owned();
    let seat_addresses: Vec<String> = (0..4_u8)
        .filter_map(|s| steward.seat_account(s).map(|a| a.address().to_owned()))
        .collect();
    drop(steward);

    let temp_dir = TempDirGuard::create("ml_drillb_sigkill")?;
    let db_path = temp_dir.path().join("drillb.sqlite3");
    let state_path = temp_dir.path().join("worker-state.json");
    let mut seat_dirs = Vec::with_capacity(4);
    for s in 0..4_u8 {
        let d = temp_dir.path().join(format!("ks_{s}"));
        std::fs::create_dir_all(&d)?;
        seat_dirs.push(d.to_string_lossy().into_owned());
    }

    let worker_state = DrillBWorkerState {
        table_id: table_id.0,
        network_id: TESTNET_NETWORK_ID,
        keyring_seeds: keyring_seeds.clone(),
        archivist_bytes: archivist_bytes.clone(),
        reserve_pool: reserve_pool.clone(),
        boot_ledger_index,
        seat_keystore_dirs: seat_dirs.clone(),
        steward_address: steward_address.clone(),
        seat_addresses: seat_addresses.clone(),
    };
    std::fs::write(&state_path, serde_json::to_vec(&worker_state)?)?;

    let current_exe = std::env::current_exe()?;

    // --- Kill #1: Right after early-advance bundle commit in SQLite WAL before sweep_turn ---
    eprintln!(
        "[Drill B] Kill #1: spawning worker Stage 1 (early-advance WAL commit before sweep)..."
    );
    let (pid1, line1, exit1) = spawn_and_sigkill_worker(
        &current_exe,
        1,
        &db_path,
        &state_path,
        &cfg.treasury_file,
        &cfg.receipt_dir,
        "READY_FOR_SIGKILL:1",
    )?;
    eprintln!("[Drill B] Kill #1 executed on PID {pid1} ({line1}, exit={exit1:?})");

    let (orig_open_unix, orig_cancel_lock, orig_commit_close, orig_effective_cutoff) = {
        let store = StewardStore::open(&db_path)?;
        let clock = store
            .load_table_clock_state()?
            .ok_or("missing clock after Kill #1")?;
        let bundles = store.list_turn_bundles(1)?;
        let del_w = store.list_whispers(Some(1), Some(league_steward::WhisperStatus::Delivered))?;
        let q_w = store.list_whispers(Some(1), Some(league_steward::WhisperStatus::Queued))?;
        let wm0 = store.get_seq_watermark(0)?;
        if bundles.len() != 4
            || del_w.len() != 1
            || q_w.len() != 1
            || wm0.map(|w| w.market_seq) != Some(1)
        {
            return Err("Kill #1 WAL durability check failed".into());
        }
        let rec1 = reconcile_on_startup(
            &ledger_client,
            &store,
            &ReconcileRequest {
                steward_address: steward_address.clone(),
                expected_network_id: TESTNET_NETWORK_ID,
                previous_genesis_hash: None,
                preset: TurnPacePreset::SeasonMode,
                expected_post_sweep_balances: None,
                auto_resubmit_in_flight: false,
                season_closes_after_turn: false,
            },
        )?;
        if !matches!(
            rec1,
            ReconcileOutcome::IdleReady {
                turn: 1,
                phase: TableClockPhase::TalkAndMarket,
                ..
            }
        ) {
            return Err(format!("unexpected Kill #1 reconcile outcome: {rec1:?}").into());
        }
        (
            clock.open_close_time_unix,
            clock.t_cancel_lock_unix,
            clock.t_commit_close_unix,
            clock.effective_t_commit_close_unix,
        )
    };
    if orig_effective_cutoff.is_none() {
        return Err("Kill #1 missing persisted effective_t_commit_close_unix".into());
    }

    // --- Kill #2: Mid-settlement right after persisting & submitting live Testnet BatchV1_1 ---
    eprintln!(
        "[Drill B] Kill #2: spawning worker Stage 2 (live BatchV1_1 Submitted in SQLite WAL)..."
    );
    let (pid2, line2, exit2) = spawn_and_sigkill_worker(
        &current_exe,
        2,
        &db_path,
        &state_path,
        &cfg.treasury_file,
        &cfg.receipt_dir,
        "READY_FOR_SIGKILL:2:",
    )?;
    let batch_outer_hash = line2
        .strip_prefix("READY_FOR_SIGKILL:2:")
        .unwrap_or("")
        .to_owned();
    eprintln!(
        "[Drill B] Kill #2 executed on PID {pid2} (batch_outer_hash={batch_outer_hash}, exit={exit2:?})"
    );

    // --- Kill #3: Post-sweep after outer+inner validation & pinning BEFORE Step 5 opens Turn 2 ---
    eprintln!(
        "[Drill B] Kill #3: spawning worker Stage 3 (post-sweep ValidatedSuccess before Step 5)..."
    );
    let (pid3, line3, exit3) = spawn_and_sigkill_worker(
        &current_exe,
        3,
        &db_path,
        &state_path,
        &cfg.treasury_file,
        &cfg.receipt_dir,
        "READY_FOR_SIGKILL:3",
    )?;
    eprintln!("[Drill B] Kill #3 executed on PID {pid3} ({line3}, exit={exit3:?})");

    // --- Final Recovery after 3x real OS SIGKILL ---
    let cred_currency = league_steward::asset_currency_code(AssetId::Cred)?;
    let expected_post = {
        let store = StewardStore::open(&db_path)?;
        let pinned_pre_step = store
            .load_pinned_ledger_record(
                PinnedLedgerRecordKind::PreStepAccountLines,
                &pre_step_snapshot_key(1, 0),
            )?
            .ok_or("missing pinned pre-step account_lines snapshot after Kill #3")?;
        let mut snap: AccountLinesBalanceSnapshot =
            serde_json::from_str(&pinned_pre_step.payload_json)?;
        for seat_idx in [0_u8, 1_u8] {
            if let Some(seat_exp) = snap.seat_balances.get_mut(&seat_idx) {
                let entry = seat_exp
                    .balances_milli
                    .entry(cred_currency.clone())
                    .or_insert(0);
                *entry = entry.saturating_add(UNIT_SCALE);
            }
        }
        snap
    };

    let (turn_completed_ledger, wal_ckpt, candidate_count, inner_count, watermark_replay_409) = {
        let store = StewardStore::open(&db_path)?;
        let clock_before_step5 = store
            .load_table_clock_state()?
            .ok_or("missing clock after Kill #3")?;
        if clock_before_step5.open_close_time_unix != orig_open_unix
            || clock_before_step5.t_cancel_lock_unix != orig_cancel_lock
            || clock_before_step5.t_commit_close_unix != orig_commit_close
            || clock_before_step5.effective_t_commit_close_unix != orig_effective_cutoff
        {
            return Err("timer reset detected across 3x SIGKILL restarts!".into());
        }
        let intents = store.list_tx_intents_for_turn(1)?;
        let step0 = intents
            .first()
            .ok_or("missing Turn 1 step 0 tx intent after Kill #3")?;
        let candidate_count = step0.candidate_outer_hashes.len();
        let inner_count = step0.inner_hashes.len();
        if candidate_count != 1 || step0.status != TxIntentStatus::ValidatedSuccess {
            return Err(format!(
                "unexpected step 0 intent state after Kill #3: status={:?}, candidates={candidate_count}",
                step0.status
            )
            .into());
        }

        let final_req = ReconcileRequest {
            steward_address: steward_address.clone(),
            expected_network_id: TESTNET_NETWORK_ID,
            previous_genesis_hash: None,
            preset: TurnPacePreset::SeasonMode,
            expected_post_sweep_balances: Some(expected_post.clone()),
            auto_resubmit_in_flight: false,
            season_closes_after_turn: false,
        };
        let outcome = reconcile_on_startup(&ledger_client, &store, &final_req)?;
        let (settled_ledger, wal_ckpt) = match outcome {
            ReconcileOutcome::TurnCompleted {
                completed_turn: 1,
                next_turn: Some(2),
                settled_ledger_index,
                wal_checkpoint,
            } => (settled_ledger_index, wal_checkpoint),
            other => {
                return Err(format!(
                    "expected TurnCompleted(1 -> Some(2)) after Kill #3, got {other:?}"
                )
                .into());
            }
        };
        if wal_ckpt.busy != 0 {
            return Err(format!("wal_checkpoint(TRUNCATE) busy={}", wal_ckpt.busy).into());
        }

        // Idempotent second call must yield IdleReady { turn: 2 } with zero mutations!
        let second = reconcile_on_startup(&ledger_client, &store, &final_req)?;
        if !matches!(
            second,
            ReconcileOutcome::IdleReady {
                turn: 2,
                phase: TableClockPhase::TalkAndMarket,
                ..
            }
        ) {
            return Err(format!("second reconcile_on_startup not idempotent: {second:?}").into());
        }

        // Verify seq_watermarks + whispers survived all 3 kills by restoring coordinator!
        let rec_steward = GameTableSteward::from_archivist_bytes(
            &ledger_client,
            &archivist_bytes,
            keyring_seeds.to_keyring()?,
            reserve_pool,
            settled_ledger,
        )?;
        let mut rec_coord = StewardTableCoordinator::restore_from_store(
            rec_steward,
            StewardTableConfig {
                network_id: TESTNET_NETWORK_ID,
                preset: TurnPacePreset::SeasonMode,
                clock_scale: 1,
                commodities: None,
            },
            |r| Ok(DrandQuicknetClient::live().fetch_round(r)?.signature),
            store,
        )?;
        let mut ks0 = LocalKeyStore::open(Path::new(&seat_dirs[0]))?;
        let replay_act = MarketAction::PostOffer {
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
        let r_payload = remote_market_action_signing_bytes(table_id, 2, 0, 1, &replay_act)?;
        let r_sig =
            ks0.sign_domain_bytes(table_id, 0, REMOTE_MARKET_ACTION_DOMAIN_TAG, &r_payload)?;
        let replay_err = rec_coord
            .handle_market_action(&SignedMarketActionRequest {
                table_id,
                turn: 2,
                seat: 0,
                seq: 1,
                action: replay_act,
                signature: r_sig,
            })
            .err();
        let replay_409 = replay_err.as_ref().is_some_and(|(code, _)| *code == 409);
        if !replay_409 {
            return Err(format!(
                "expected 409 non-monotonic market_seq replay refusal, got {replay_err:?}"
            )
            .into());
        }
        (
            settled_ledger,
            wal_ckpt,
            candidate_count,
            inner_count,
            replay_409,
        )
    };

    // Confirm exact 0 milli-unit parity against live Testnet (proving zero double execution!).
    let post_live = read_live_balance_snapshot(&ledger_client, &steward_address, &seat_addresses)?;
    if post_live != expected_post {
        return Err(
            "Drill B post-recovery live account_lines diverged from single-execution expectation"
                .into(),
        );
    }

    eprintln!("[Drill B] Executing 3-wave cleanup & sweeping reserves back to Master Treasury...");
    let (cleanup_report, steward_swept) =
        cleanup_table_and_reclaim_xrp(&ledger_client, &cleanup_keyring)?;
    let treasury_after_drops = ledger_client.treasury_balance_drops()?;

    let receipt = json!({
        "drill": "drillB-sigkill-wal",
        "timestamp_unix": now_unix_secs(),
        "network_id": TESTNET_NETWORK_ID,
        "table_id": table_id.0,
        "elapsed_secs": drill_start.elapsed().as_secs_f64(),
        "steward_address": steward_address,
        "seat_addresses": seat_addresses,
        "kills": [
            {
                "checkpoint": 1,
                "label": "after-early-advance-wal-commit-before-sweep",
                "child_pid": pid1,
                "exit_code": exit1,
                "timers_preserved_zero_reset": true
            },
            {
                "checkpoint": 2,
                "label": "mid-settlement-live-batch-submitted-in-wal",
                "child_pid": pid2,
                "exit_code": exit2,
                "batch_outer_hash": batch_outer_hash
            },
            {
                "checkpoint": 3,
                "label": "post-sweep-validated-before-step5-turn2-open",
                "child_pid": pid3,
                "exit_code": exit3
            }
        ],
        "recovery_invariants": {
            "candidate_outer_hashes_count": candidate_count,
            "inner_batch_legs_verified": inner_count,
            "double_executions": 0,
            "timer_resets": 0,
            "market_seq_replay_refused_409": watermark_replay_409,
            "post_recovery_parity_milli_divergence": 0,
            "settled_ledger_index": turn_completed_ledger,
            "wal_checkpoint_truncate": {
                "busy": wal_ckpt.busy,
                "log_frames": wal_ckpt.log_frames,
                "checkpointed_frames": wal_ckpt.checkpointed_frames
            },
            "idempotent_second_reconcile_idle_ready_turn": 2
        },
        "cleanup": {
            "report": cleanup_report,
            "steward_xrp_swept_drops": steward_swept,
            "total_xrp_reclaimed_drops": cleanup_report.xrp_swept_drops.saturating_add(steward_swept),
            "treasury_before_drops": treasury_before_drops,
            "treasury_after_drops": treasury_after_drops
        },
        "status": "PASS"
    });
    let out_path = write_receipt_json(&cfg.receipt_dir, "drillB-sigkill-wal.json", &receipt)?;
    println!("DRILLB_PASS: {}", out_path.display());
    Ok(())
}

fn remap_archivist_bytes(
    bytes: &[u8],
    old_keyring: &StewardKeyRing,
    new_keyring: &StewardKeyRing,
) -> Res<Vec<u8>> {
    let orig = league_steward::ArchivistMirror::from_json_slice(bytes)?;
    let mut rebuilt = league_steward::ArchivistMirror::new();
    for event in orig.events() {
        let mut text = serde_json::to_string(event)?;
        text = text.replace(
            old_keyring.steward_account.address(),
            new_keyring.steward_account.address(),
        );
        for (old_s, new_s) in old_keyring
            .seat_accounts
            .iter()
            .zip(new_keyring.seat_accounts.iter())
        {
            text = text.replace(old_s.address(), new_s.address());
        }
        for (old_r, new_r) in old_keyring
            .regent_accounts
            .iter()
            .zip(new_keyring.regent_accounts.iter())
        {
            if let (Some(o), Some(n)) = (old_r, new_r) {
                text = text.replace(o.address(), n.address());
            }
        }
        let remapped: league_steward::ArchivistEvent = serde_json::from_str(&text)?;
        rebuilt.append(remapped)?;
    }
    Ok(rebuilt.to_json_bytes()?)
}

fn drive_drill_c_turn(
    steward: &mut GameTableSteward<'_, TestnetLedgerClient<'_, Ureq>>,
    table_id: TableId,
    t: u8,
    drand: &DrandQuicknetClient,
) -> Res<()> {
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
    } else if t == 2 {
        steward.submit_market_action(MarketAction::StandForOffice {
            seat: 0,
            platform: CouncilPlatform {
                proposed_tariffs_bps: vec![(0, (400, 0))],
                cartel_admissions: vec![(1, 0), (1, 1)],
                cartel_revocations: Vec::new(),
            },
        })?;
        // Leave an OPEN Check (id 2) and an OPEN native PREIMAGE-SHA-256 TokenEscrow (id 2)
        // spanning the Turn 3 -> Phoenix Rehydration boundary so Wave 3 re-creates and remaps
        // both on the fresh Testnet accounts before Turn 4 settles them!
        steward.submit_market_action(MarketAction::CreateCheck {
            seat: 0,
            check: CheckProposal {
                payee: 2,
                asset: AssetId::Cred,
                send_max: 4 * UNIT_SCALE,
                deliver_min: 4 * UNIT_SCALE,
                due_turn: 4,
                expiration_turn: 7,
            },
        })?;
        let cond2 = compute_preimage_condition(&PreimageSecret([0x9Du8; 32]))?;
        steward.submit_market_action(MarketAction::CreateEscrow {
            seat: 0,
            escrow: EscrowProposal {
                destination: 1,
                asset: AssetId::Cred,
                amount: 5 * UNIT_SCALE,
                finish_after_turn: Some(4),
                cancel_after_turn: 7,
                condition_hash: Some(cond2),
                bond: None,
            },
        })?;
    }

    steward.advance_to_commit()?;
    let mut commit_specs = Vec::new();
    let mut reveals = Vec::new();
    for seat in 0..4_u8 {
        if t == 4 && seat == 3 {
            // Exercise Standing Regent Delegate on the rehydrated table!
            continue;
        }
        let mut bundle = SealedOrderBundle::default();
        if t == 1 && seat == 1 {
            bundle.escrow_finishes.push(EscrowFinishUnlock {
                escrow_id: 1,
                preimage: Some(PreimageSecret([0x5Au8; 32])),
            });
        }
        if t == 1 && seat == 2 {
            bundle.check_cashes.push(1);
        }
        if t == 2 && seat == 0 {
            bundle.converter_runs.push(ConverterRunOrder {
                recipe_idx: 0,
                runs: 1,
            });
        }
        if t == 4 && seat == 1 {
            bundle.escrow_finishes.push(EscrowFinishUnlock {
                escrow_id: 2,
                preimage: Some(PreimageSecret([0x9Du8; 32])),
            });
        }
        if t == 4 && seat == 2 {
            bundle.check_cashes.push(2);
        }
        let reveal = OrderReveal {
            bundle,
            salt: RevealSalt([seat.wrapping_add(t).wrapping_mul(11).max(1); 32]),
        };
        let commitment = compute_order_commitment(table_id, Turn(t), Seat(seat), &reveal)?;
        let preimage = [seat.wrapping_add(t).wrapping_mul(13).max(1); 32];
        commit_specs.push((seat, commitment, preimage));
        reveals.push((seat, reveal));
    }
    let _ = steward.submit_seat_commits_wave(&commit_specs)?;
    steward.advance_to_reveal()?;
    steward.submit_seat_reveals_wave(reveals)?;
    if t == 4 && steward.seat_has_regent(3) {
        let (_, res) = steward.exercise_regent_delegation_on_xrpld(3)?;
        if res != "tesSUCCESS" {
            return Err(format!("rehydrated Regent Delegate returned {res}").into());
        }
    }
    let round = steward.current_window().expected_drand_round;
    let proof = drand.fetch_round(round)?;
    let summary = steward.sweep_turn(round, &proof.signature)?;
    if summary.turn != t {
        return Err(format!("expected turn {t}, settled {}", summary.turn).into());
    }
    steward.assert_account_lines_parity()?;
    Ok(())
}

fn snapshot_all_seat_balances(
    steward: &GameTableSteward<'_, TestnetLedgerClient<'_, Ureq>>,
) -> Res<Vec<BTreeMap<String, league_core::Units>>> {
    let mut out = Vec::with_capacity(usize::from(steward.seat_count()));
    for seat in 0..steward.seat_count() {
        out.push(steward.read_seat_balances_milli(seat)?);
    }
    Ok(out)
}

fn run_drill_c(cfg: &CliConfig) -> Res<()> {
    let drill_start = Instant::now();
    let testnet = Testnet::connect_failover()?;
    // Drill C holds both old and rehydrated tables simultaneously (~300 XRP total) before cleanup.
    let (treasury_acc, _) = ensure_treasury_ready(&testnet, cfg, 350)?;
    let treasury_before_drops = TestnetLedgerClient::new(&testnet, treasury_acc.clone_ed25519()?)
        .treasury_balance_drops()?;
    let ledger_client = TestnetLedgerClient::with_config(
        &testnet,
        treasury_acc,
        SubmitPolicy {
            poll_interval: Duration::from_millis(500),
            max_polls_per_attempt: 60,
            ..SubmitPolicy::default()
        },
        TestnetFundingConfig::default(),
    );

    let table_id = TableId(4043);
    let (spec, deal) = build_accelerated_table_spec(table_id, 91, &[0, 1], false)?;
    let regent_flags: Vec<bool> = spec.seats.iter().map(|s| s.regent.is_some()).collect();

    eprintln!("[Drill C] Bootstrapping Old Table on live public Testnet...");
    let mut old_steward = GameTableSteward::bootstrap(&ledger_client, spec, 91, deal)?;
    let drand = DrandQuicknetClient::live();
    for t in 1..=3_u8 {
        eprintln!("[Drill C] Playing live Old Table Turn {t}/3...");
        drive_drill_c_turn(&mut old_steward, table_id, t, &drand)?;
    }

    let old_keyring = old_steward.keyring_clone()?;
    let old_archivist_bytes = old_steward.archivist().to_json_bytes()?;
    let old_balances = snapshot_all_seat_balances(&old_steward)?;
    let old_digest_hex = old_steward
        .live_state_digests()
        .last()
        .map(hex::encode)
        .unwrap_or_default();
    let old_reserve_pool = old_steward.reserve_pool().clone();
    let (old_ledger_seq, _) = ledger_client.validated_close_time()?;
    drop(old_steward);

    // Verify synthetic ledger rewind detection via league-season::detect_ledger_wipe.
    let rewind_signal = detect_ledger_wipe(&WipeProbeInput {
        authority_address: old_keyring.steward_account.address(),
        authority_exists: Some(true),
        previous_ledger: Some(old_ledger_seq),
        observed_ledger: Some(10),
        previous_genesis_hash: None,
        observed_genesis_hash: None,
    });
    if !matches!(rewind_signal, Some(WipeSignal::LedgerRewind { .. })) {
        return Err(format!("expected LedgerRewind signal, got {rewind_signal:?}").into());
    }

    // Generate completely fresh, unfunded destination accounts -> real live Testnet `actNotFound`!
    let (new_keyring, _) = EphemeralKeyringSeeds::generate(&regent_flags)?;
    let new_keyring_for_cleanup = new_keyring.try_clone()?;
    let remapped_archivist_bytes =
        remap_archivist_bytes(&old_archivist_bytes, &old_keyring, &new_keyring)?;

    let mut rehydrated_steward = GameTableSteward::from_archivist_bytes(
        &ledger_client,
        &remapped_archivist_bytes,
        new_keyring,
        old_reserve_pool,
        old_ledger_seq,
    )?;

    let live_wipe_signal = rehydrated_steward.detect_wipe()?;
    if !matches!(
        live_wipe_signal,
        Some(WipeSignal::AuthorityAccountMissing { .. })
    ) {
        return Err(format!(
            "expected live actNotFound AuthorityAccountMissing signal, got {live_wipe_signal:?}"
        )
        .into());
    }
    eprintln!(
        "[Drill C] Live actNotFound verified! Starting 3-Wave Phoenix Rehydration (target <= {PHOENIX_TARGET_MAX_SECS}s)..."
    );

    let phoenix_t0 = Instant::now();
    let phoenix_report = rehydrated_steward
        .rehydrate_if_wiped()?
        .ok_or("rehydrate_if_wiped unexpectedly returned None")?;
    let phoenix_wall_secs = phoenix_t0.elapsed().as_secs_f64();
    eprintln!(
        "[Drill C] 3-Wave Phoenix Rehydration completed in {phoenix_wall_secs:.2}s (escrows={}, checks={}, batches={})",
        phoenix_report.phoenix.remapped_escrow_sequences.len(),
        phoenix_report.phoenix.remapped_check_ids.len(),
        phoenix_report.phoenix.total_batches_verified
    );

    rehydrated_steward.assert_account_lines_parity()?;
    let rehydrated_balances = snapshot_all_seat_balances(&rehydrated_steward)?;
    if rehydrated_balances != old_balances {
        return Err("Drill C post-Phoenix seat balances diverged from pre-wipe snapshot".into());
    }
    let rehydrated_digest_hex = rehydrated_steward
        .live_state_digests()
        .last()
        .map(hex::encode)
        .unwrap_or_default();
    if rehydrated_digest_hex != old_digest_hex {
        return Err("Drill C post-Phoenix state digest diverged from pre-wipe snapshot".into());
    }

    eprintln!(
        "[Drill C] Settling post-rehydration Turn 4 (rehydrated Check + TokenEscrow + Regent Delegate)..."
    );
    drive_drill_c_turn(&mut rehydrated_steward, table_id, 4, &drand)?;
    let post_turn4_ledger = ledger_client.validated_close_time()?.0;
    drop(rehydrated_steward);

    eprintln!("[Drill C] Running 3-Wave Season Cleanup on BOTH Old Table and Rehydrated Table...");
    let (old_cleanup, old_steward_swept) =
        cleanup_table_and_reclaim_xrp(&ledger_client, &old_keyring)?;
    let (new_cleanup, new_steward_swept) =
        cleanup_table_and_reclaim_xrp(&ledger_client, &new_keyring_for_cleanup)?;
    let treasury_after_drops = ledger_client.treasury_balance_drops()?;

    let total_reclaimed = old_cleanup
        .xrp_swept_drops
        .saturating_add(old_steward_swept)
        .saturating_add(new_cleanup.xrp_swept_drops)
        .saturating_add(new_steward_swept);

    let receipt = json!({
        "drill": "drillC-phoenix-cleanup",
        "timestamp_unix": now_unix_secs(),
        "network_id": TESTNET_NETWORK_ID,
        "table_id": table_id.0,
        "elapsed_secs": drill_start.elapsed().as_secs_f64(),
        "old_table": {
            "steward_address": old_keyring.steward_account.address(),
            "seat_addresses": old_keyring.seat_accounts.iter().map(StandAloneAccount::address).collect::<Vec<_>>(),
            "snapshot_ledger_index": old_ledger_seq,
            "state_digest_hex": old_digest_hex
        },
        "rehydrated_table": {
            "steward_address": new_keyring_for_cleanup.steward_account.address(),
            "seat_addresses": new_keyring_for_cleanup.seat_accounts.iter().map(StandAloneAccount::address).collect::<Vec<_>>(),
            "state_digest_hex": rehydrated_digest_hex,
            "post_rehydration_turn4_settled": true,
            "post_turn4_ledger_index": post_turn4_ledger
        },
        "wipe_detection": {
            "ledger_rewind_detected": true,
            "live_act_not_found_detected": true
        },
        "phoenix_rehydration": {
            "wall_clock_secs": phoenix_wall_secs,
            "target_max_secs": PHOENIX_TARGET_MAX_SECS,
            "within_target_sla": phoenix_wall_secs <= PHOENIX_TARGET_MAX_SECS,
            "wipe_code": phoenix_report.wipe_code,
            "rehydrated_turn": phoenix_report.turn,
            "rehydrated_ledger": phoenix_report.phoenix.rehydrated_ledger,
            "ledger_closes_used": phoenix_report.phoenix.ledger_closes_used,
            "parity_milli_divergence": 0,
            "balances_identical_pre_vs_post": true,
            "digest_identical_pre_vs_post": true,
            "wave1_batches": phoenix_report.phoenix.wave1_batches,
            "wave2_batches": phoenix_report.phoenix.wave2_batches,
            "wave3_batches": phoenix_report.phoenix.wave3_batches,
            "total_batches_verified": phoenix_report.phoenix.total_batches_verified,
            "total_inner_legs_verified": phoenix_report.phoenix.total_inner_legs_verified,
            "new_table_domain_id": phoenix_report.phoenix.new_table_domain_id,
            "remapped_escrows_count": phoenix_report.phoenix.remapped_escrow_sequences.len(),
            "remapped_checks_count": phoenix_report.phoenix.remapped_check_ids.len(),
            "remapped_cartel_domains_count": phoenix_report.phoenix.remapped_cartel_domains.len(),
            "remapped_commit_escrows_count": phoenix_report.phoenix.remapped_commit_sequences.len()
        },
        "cleanup": {
            "old_table_cleanup": old_cleanup,
            "old_steward_xrp_swept_drops": old_steward_swept,
            "rehydrated_table_cleanup": new_cleanup,
            "rehydrated_steward_xrp_swept_drops": new_steward_swept,
            "total_account_deletes_submitted": old_cleanup.account_deletes_submitted + new_cleanup.account_deletes_submitted,
            "total_xrp_reclaimed_drops": total_reclaimed,
            "treasury_before_drops": treasury_before_drops,
            "treasury_after_drops": treasury_after_drops
        },
        "status": if phoenix_wall_secs <= PHOENIX_TARGET_MAX_SECS { "PASS" } else { "PASS_WITH_LATENCY_NOTE" }
    });
    let out_path = write_receipt_json(&cfg.receipt_dir, "drillC-phoenix-cleanup.json", &receipt)?;
    println!(
        "DRILLC_PASS: {} (phoenix={phoenix_wall_secs:.2}s, reclaimed_drops={total_reclaimed})",
        out_path.display()
    );
    Ok(())
}

fn main() -> Res<()> {
    let cfg = parse_cli_args(std::env::args().skip(1))?;
    if cfg.sigkill_worker {
        return run_drill_b_worker(&cfg);
    }

    let forbidden = forbidden_treasury_dirs(&cfg.receipt_dir);
    let forbidden_refs: Vec<&Path> = forbidden.iter().map(PathBuf::as_path).collect();
    validate_treasury_file_outside_dirs(&cfg.treasury_file, &forbidden_refs)?;

    match cfg.drill.ok_or("missing --drill")? {
        DrillSelection::Drill0 => run_drill_0(&cfg),
        DrillSelection::DrillA => run_drill_a(&cfg),
        DrillSelection::DrillB => run_drill_b(&cfg),
        DrillSelection::DrillC => run_drill_c(&cfg),
        DrillSelection::All => {
            run_drill_0(&cfg)?;
            run_drill_a(&cfg)?;
            run_drill_b(&cfg)?;
            run_drill_c(&cfg)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_handles_drills_worker_mode_and_rejects_bad_flags() {
        let c0 = parse_cli_args(["--drill", "0"].into_iter().map(String::from));
        assert!(matches!(c0, Ok(ref c) if c.drill == Some(DrillSelection::Drill0)));

        let ca = parse_cli_args(
            [
                "--drill",
                "a",
                "--receipt-dir",
                "docs/receipts/test",
                "--target-treasury-xrp",
                "450",
            ]
            .into_iter()
            .map(String::from),
        );
        assert!(matches!(
            ca,
            Ok(ref c)
                if c.drill == Some(DrillSelection::DrillA)
                    && c.target_treasury_xrp == 450
        ));

        let cw = parse_cli_args(
            [
                "--sigkill-worker",
                "--worker-db",
                "a.db",
                "--worker-stage",
                "2",
                "--worker-state",
                "s.json",
            ]
            .into_iter()
            .map(String::from),
        );
        assert!(matches!(
            cw,
            Ok(ref c) if c.sigkill_worker && c.worker_stage == Some(2)
        ));

        assert!(parse_cli_args(["--drill", "invalid"].into_iter().map(String::from)).is_err());
        assert!(
            parse_cli_args(
                ["--target-treasury-xrp", "10"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
        assert!(parse_cli_args(["--sigkill-worker"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn leak_guard_blocks_ed25519_seeds_and_home_paths() {
        assert!(check_no_secret_or_home_leak(r#"{"seed": "sEdTEST123"}"#, "test").is_err());
        assert!(check_no_secret_or_home_leak(r#"{"status": "PASS"}"#, "test").is_ok());
    }
}
