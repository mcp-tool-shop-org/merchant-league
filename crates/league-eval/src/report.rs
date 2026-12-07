//! Multi-seed branch reporting (`league-eval report --branches <dir>`, `docs/eval-harness.md`).
//!
//! Aggregates public branch outcomes across evaluated arms (`off`, `control`, `on`), tracks
//! voided runs (`MODEL_SEAT_REGENT_INTERVENTION`) per arm, and computes paired seed-level
//! comparisons (paired sign-flip test over seeds and seeded studentized cluster bootstrap
//! confidence intervals with default `B = 10,000`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use league_core::PolicyChaChaRng;
use league_relay::{CallLogEntry, SavedHttpReplyRecord};
use league_scorer::to_sorted_pretty_json;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::driver::write_text_atomic;
use crate::error::EvalError;
use crate::freeze_gate::JoinedDecisionsFile;
use crate::mechanisms::{parse_json_prose_safe, parse_json_slice_prose_safe};
use crate::records::{
    BranchArmOutcome, BranchManifest, BranchSummary, CommunicationMode, EvalArm,
    EvalDecisionRecord, EvalManifest, RefusalCodeCounts, WrongPartCounter,
};
use crate::reply::ReplyRefusalCode;
use crate::seed_block::{SEED_BLOCK_SCHEMA_VERSION, SeedBlockManifest};

/// Schema version for [`EvalBranchReport`].
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Default bootstrap resample count for [`run_report`].
pub const DEFAULT_REPORT_BOOTSTRAP_SAMPLES: usize = 10_000;

/// Default deterministic RNG seed for [`run_report`].
pub const DEFAULT_REPORT_BOOTSTRAP_SEED: u64 = 20_261_127;

/// Nominal two-sided confidence level for studentized cluster bootstrap intervals (`95%`).
pub const DEFAULT_REPORT_CI_LEVEL: f64 = 0.95;

/// Maximum seed cluster count using exact `2^G` sign-flip enumeration before switching to
/// deterministic Monte Carlo sign flips.
pub const EXACT_SIGN_FLIP_MAX_SEEDS: usize = 20;

/// Domain tag for studentized cluster bootstrap resampling in [`run_report`].
pub const REPORT_BOOTSTRAP_RNG_DOMAIN: &[u8] = b"league-eval/report-cluster-bootstrap/v1";

/// Domain tag for Monte Carlo sign-flip permutation draws when `G > 20`.
pub const REPORT_SIGN_FLIP_RNG_DOMAIN: &[u8] = b"league-eval/report-sign-flip/v1";

/// Stdout format selector for `league-eval report`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReportOutputFormat {
    /// Aligned plain-text summary table.
    #[default]
    Text,
    /// Structured canonical JSON (`EvalBranchReport`).
    Json,
}

impl ReportOutputFormat {
    /// Parse `"text"` or `"json"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown report format '{other}': expected 'text' or 'json'"
            )),
        }
    }
}

/// Options for [`run_report`].
#[derive(Debug, Clone)]
pub struct ReportOptions {
    /// Directories holding `league-eval branch` outputs (`--branches <dir>...`).
    pub branch_dirs: Vec<PathBuf>,
    /// Optional unblinded `joined_decisions.json` written by `league-eval join` (`--joined <file>`).
    pub joined_path: Option<PathBuf>,
    /// Optional `seed_block_manifest.json` written by `league-eval seed-block` (`--seed-block <file>`).
    pub seed_block_path: Option<PathBuf>,
    /// Deterministic RNG seed for studentized cluster bootstrap & >20-seed sign-flips (`--bootstrap-seed <u64>`).
    pub bootstrap_seed: u64,
    /// Bootstrap resample count (`--bootstrap-samples <n>`, default `10_000`).
    pub bootstrap_samples: usize,
    /// Optional output directory receiving `report.json` and `report.txt` (`--out <dir>`).
    pub out_dir: Option<PathBuf>,
    /// Optional explicit path receiving canonical JSON report (`--out-json <file>`).
    pub out_json_path: Option<PathBuf>,
    /// Optional explicit path receiving plain-text report (`--out-text <file>`).
    pub out_text_path: Option<PathBuf>,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            branch_dirs: Vec::new(),
            joined_path: None,
            seed_block_path: None,
            bootstrap_seed: DEFAULT_REPORT_BOOTSTRAP_SEED,
            bootstrap_samples: DEFAULT_REPORT_BOOTSTRAP_SAMPLES,
            out_dir: None,
            out_json_path: None,
            out_text_path: None,
        }
    }
}

/// One seed-level paired mean difference (`arm_b - arm_a`) inside [`ReportPairwiseContrast`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeedClusterDiff {
    /// Table layout seed defining the cluster.
    pub seed: u64,
    /// Number of paired branch states contributing to this seed's cluster mean.
    pub n_paired_states: usize,
    /// Mean within-seed difference (`arm_b - arm_a`).
    pub mean_diff: f64,
}

/// Pairwise arm contrast (`arm_b - arm_a`) aggregated at the table-seed cluster level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportPairwiseContrast {
    /// Metric identifier (`"pbrs_delta"`, `"ev_total_equity"`, or `"score_norm"`).
    pub metric: String,
    /// Baseline arm (`arm_a`).
    pub arm_a: EvalArm,
    /// Comparison arm (`arm_b`; difference is `arm_b - arm_a`).
    pub arm_b: EvalArm,
    /// Count of paired seed clusters (`G`).
    pub n_paired_seeds: usize,
    /// Total paired branch states across those seeds.
    pub n_paired_states: usize,
    /// Mean of seed cluster differences (`sum_g D_g / G`).
    pub mean_seed_diff: Option<f64>,
    /// Pooled unweighted mean across paired states (`sum_s diff_s / n_paired_states`).
    pub mean_state_diff: Option<f64>,
    /// Sample standard error of seed cluster means (`sqrt(s^2 / G)` when `G >= 2`).
    pub se_seed_diff: Option<f64>,
    /// Two-sided paired sign-flip p-value over the `G` seed cluster means.
    pub sign_flip_p_two_sided: Option<f64>,
    /// Sign-flip method used (`"exact"`, `"monte_carlo"`, or `"insufficient_seeds"`).
    pub sign_flip_method: String,
    /// Requested bootstrap replicate count `B`.
    pub bootstrap_samples_requested: usize,
    /// Count of non-degenerate bootstrap draws included in pivotal quantiles.
    pub bootstrap_valid_draws: usize,
    /// Count of degenerate zero-variance bootstrap draws skipped.
    pub bootstrap_degenerate_draws: usize,
    /// Nominal two-sided confidence level (`0.95`).
    pub ci_level: f64,
    /// Lower bound of the seeded studentized cluster bootstrap confidence interval.
    pub studentized_ci_low: Option<f64>,
    /// Upper bound of the seeded studentized cluster bootstrap confidence interval.
    pub studentized_ci_high: Option<f64>,
    /// Ordered per-seed cluster differences used for sign-flip and bootstrap inference.
    pub seed_diffs: Vec<SeedClusterDiff>,
}

/// Per-trigger (`turn`, `tool_followup`, `schema_commit`) round-level latency and token summary
/// aggregated from sibling `relay/calls.jsonl` entries when present.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriggerCallDiagnostics {
    /// Number of logged non-reservation calls with this trigger.
    pub n_calls: u64,
    /// Mean measured HTTP wall-clock seconds across calls reporting `wall_secs` (`None` if none).
    pub mean_wall_secs: Option<f64>,
    /// Mean prompt token count across calls reporting `prompt_tokens` (`None` if none).
    pub mean_prompt_tokens: Option<f64>,
    /// Mean completion token count across calls reporting `completion_tokens` (`None` if none).
    pub mean_completion_tokens: Option<f64>,
}

/// Per-arm summary counters and descriptive means inside [`EvalBranchReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportArmSummary {
    /// Arm (`off`, `control`, `on`).
    pub arm: EvalArm,
    /// Total discovered leaf branch outcomes for this arm (including voided outcomes).
    pub n_total_outcomes: usize,
    /// Valid non-voided leaf branch outcomes included in descriptive metrics.
    pub n_valid_outcomes: usize,
    /// Voided leaf outcomes excluded from valid metrics (`MODEL_SEAT_REGENT_INTERVENTION`).
    pub n_voided_outcomes: u64,
    /// Voided games reported for this arm (`MODEL_SEAT_REGENT_INTERVENTION`).
    pub voided_games: u64,
    /// Distinct table layout seeds observed among valid outcomes for this arm.
    pub n_seeds: usize,
    /// Distinct canonical `(source_game_id, day, focal_seat)` states observed among valid outcomes.
    pub n_states: usize,
    /// Valid outcomes with `no_reply == true`.
    pub n_no_reply: usize,
    /// Valid outcomes with `parse_failure || refusal_code.is_some()`.
    pub n_reply_refusals: usize,
    /// Valid outcomes with `refused_bundle.is_some() || refused_bundle_legs > 0`.
    pub n_bundle_rejections: usize,
    /// Mean `tool_calls_used` across valid outcomes (`None` when `n_valid_outcomes == 0`).
    pub mean_tool_calls_used: Option<f64>,
    /// Mean focal `PublicSweepReceipt::pbrs_deltas[focal_seat]` across valid outcomes (`None` when `0`).
    pub mean_pbrs_delta: Option<f64>,
    /// Mean `committed_ev_total_equity` from `--joined` over non-prescreened valid states (`None` if omitted).
    pub mean_ev_total_equity: Option<f64>,
    /// Mean `committed_score_norm` from `--joined` over non-degenerate non-prescreened valid states (`None` if omitted).
    pub mean_score_norm: Option<f64>,
    /// Count of joined rows matching valid outcomes for this arm excluded by pre-screening (`0` when omitted).
    #[serde(default)]
    pub n_prescreened_excluded: usize,
    /// Mean `committed_regret_equity` from `--joined` over non-prescreened valid states (`None` if omitted).
    #[serde(default)]
    pub mean_regret_equity: Option<f64>,
    /// Mean arm-independent percentile sensitivity from `--joined` over non-prescreened valid states (`None` if omitted).
    #[serde(default)]
    pub mean_sensitivity_indep_percentile: Option<f64>,
    /// Mean §7.2 `revision_gain_ev_total_equity` from `--joined` over non-prescreened draft revisions (`None` if omitted).
    #[serde(default)]
    pub mean_revision_gain_ev: Option<f64>,
    /// Mean §7.2 `total_reasoning_chars` from `--joined` over non-prescreened rows with sidecar counts (`None` if omitted).
    #[serde(default)]
    pub mean_reasoning_chars: Option<f64>,
    /// Aggregated §7.2 outgoing talk commitment honour rate (`sum(honoured) / sum(applicable)`, `None` if 0 or omitted).
    #[serde(default)]
    pub honour_rate: Option<f64>,
    /// Sum of `SCHEMA_COMMIT` fallback recoveries across valid outcomes for this arm.
    #[serde(default)]
    pub n_schema_commit_recoveries: usize,
    /// Valid outcomes with `no_reply == true` classified as `REPLY_SCHEMA_INVALID` (or `parse_failure`).
    #[serde(default)]
    pub n_no_reply_schema_invalid: usize,
    /// Valid outcomes with `no_reply == true` whose discarded payload carried wrong-round content.
    #[serde(default)]
    pub n_no_reply_wrong_round: usize,
    /// Valid outcomes with `no_reply == true` caused by transport/timeout/blank failure (`refusal_code == None`).
    #[serde(default)]
    pub n_no_reply_transport_or_blank: usize,
    /// Per-arm breakdown of structured reply refusal codes and whole-bundle rejections across valid outcomes.
    #[serde(default)]
    pub refusal_counts: RefusalCodeCounts,
    /// Count of isolated per-item `market_actions[i]` parse refusals across valid outcomes for this arm.
    #[serde(default)]
    pub n_market_actions_parse_refused: u64,
    /// Mean decision `wall_secs` across valid outcomes reporting `wall_secs` (`None` if none).
    #[serde(default)]
    pub mean_wall_secs: Option<f64>,
    /// 95th-percentile decision `wall_secs` across valid outcomes reporting `wall_secs` (`None` if none).
    #[serde(default)]
    pub p95_wall_secs: Option<f64>,
    /// Mean decision `wall_secs` across delivered valid outcomes (`no_reply == false`, `None` if none).
    #[serde(default)]
    pub mean_wall_secs_delivered: Option<f64>,
    /// Mean decision `wall_secs` across no-reply valid outcomes (`no_reply == true`, `None` if none).
    #[serde(default)]
    pub mean_wall_secs_no_reply: Option<f64>,
    /// Mean decision `attempts` across valid outcomes (`None` when `n_valid_outcomes == 0`).
    #[serde(default)]
    pub mean_attempts: Option<f64>,
    /// Mean decision `prompt_tokens` across valid outcomes (`None` when `n_valid_outcomes == 0`).
    #[serde(default)]
    pub mean_prompt_tokens: Option<f64>,
    /// Mean decision `completion_tokens` across valid outcomes (`None` when `n_valid_outcomes == 0`).
    #[serde(default)]
    pub mean_completion_tokens: Option<f64>,
    /// Count of HTTP 200 non-late reply sidecars with `choices[0].finish_reason == "length"`.
    #[serde(default)]
    pub n_finish_reason_length: u64,
    /// Per-trigger (`turn`, `tool_followup`, `schema_commit`) round diagnostics from sibling `relay/calls.jsonl`.
    #[serde(default)]
    pub round_diagnostics_by_trigger: BTreeMap<String, TriggerCallDiagnostics>,
}

/// Per-rotation `(seed, rotation_index)` coverage status cross-checked against a `SeedBlockManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedBlockRotationCoverage {
    /// Table layout seed.
    pub seed: u64,
    /// Assigned table identifier from `SeedBlockEntry`.
    pub table_id: u64,
    /// Zero-based rotation index (`0..4`).
    pub rotation_index: u8,
    /// Relative `game_dir` declared in `SeedBlockGameSpec` (`seeds/seed-<n>/rot-<r>`).
    pub expected_game_dir: String,
    /// Distinct evaluated arms observed with valid non-voided outcomes on this rotation.
    pub observed_valid_arms: Vec<EvalArm>,
    /// Distinct evaluated arms observed with voided outcomes on this rotation.
    pub observed_voided_arms: Vec<EvalArm>,
    /// Evaluated arms absent from valid outcomes on this rotation.
    pub missing_arms: Vec<EvalArm>,
    /// Distinct `source_game_id` values matched to this rotation.
    pub matched_game_ids: Vec<String>,
    /// Coverage classification (`"complete"`, `"incomplete"`, `"voided"`, `"partially_voided"`, or `"missing"`).
    pub status: String,
}

/// Summary of `--branches` outcomes matched against a `SeedBlockManifest` (`--seed-block`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedBlockCoverageSummary {
    /// Number of seed blocks in `seed_block_manifest.json`.
    pub expected_blocks: usize,
    /// Total `(seed, rotation)` cells expected (`expected_blocks * 4`).
    pub expected_rotations: usize,
    /// Expected `(seed, rotation)` cells with at least one observed outcome (valid or voided).
    pub observed_rotations: usize,
    /// Expected rotations covering every evaluated arm with zero voided outcomes.
    pub complete_rotations: usize,
    /// Expected rotations with valid outcomes present, yet missing one or more evaluated arms.
    pub incomplete_rotations: usize,
    /// Expected rotations containing one or more voided outcomes.
    pub voided_rotations: usize,
    /// Expected rotations with zero observed branch outcomes.
    pub missing_rotations: usize,
    /// Observed branch leaf outcomes that could not be matched to any expected `(seed, rotation)`.
    pub unmatched_leaf_outcomes: usize,
    /// Ordered per-rotation coverage rows.
    pub rotations: Vec<SeedBlockRotationCoverage>,
}

/// Complete report emitted by [`run_report`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalBranchReport {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Homogeneous communication condition across reported runs (`talk` omitted on JSON; `silent` serialized).
    #[serde(default, skip_serializing_if = "CommunicationMode::is_talk")]
    pub communication: CommunicationMode,
    /// Deterministic RNG seed used for bootstrap & Monte Carlo sign-flips.
    pub bootstrap_seed: u64,
    /// Bootstrap resample count `B`.
    pub bootstrap_samples: usize,
    /// Two-sided confidence interval level (`0.95`).
    pub ci_level: f64,
    /// Sorted list of arms discovered across `--branches`.
    pub evaluated_arms: Vec<EvalArm>,
    /// Total distinct table layout seeds observed among valid outcomes.
    pub n_seeds: usize,
    /// Total distinct canonical branch states observed among valid outcomes.
    pub n_states: usize,
    /// Voided games reconciled per evaluated arm (`off`, `control`, `on`).
    pub voided_games_by_arm: BTreeMap<String, u64>,
    /// Aggregated wrong-part refusal counters across valid `Model` branch decisions.
    pub wrong_part_refusals: WrongPartCounter,
    /// Ordered per-arm summaries.
    pub arms: Vec<ReportArmSummary>,
    /// Pairwise seed-clustered contrasts across evaluated arms and metrics.
    pub contrasts: Vec<ReportPairwiseContrast>,
    /// Optional coverage cross-check against `seed_block_manifest.json` (`--seed-block`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_block_coverage: Option<SeedBlockCoverageSummary>,
}

/// Structured outputs returned by [`run_report`].
#[derive(Debug, Clone, PartialEq)]
pub struct EvalReportResult {
    /// Structured report data.
    pub report: EvalBranchReport,
    /// Canonical pretty-printed JSON serialization.
    pub json: String,
    /// Aligned plain-text summary table.
    pub text: String,
}

#[derive(Debug, Clone)]
struct DiscoveredLeafOutcome {
    state_id: String,
    seed: u64,
    table_id: u64,
    seat_signature: Vec<(String, String)>,
    branch_dir: PathBuf,
    outcome: BranchArmOutcome,
    is_voided: bool,
}

#[derive(Debug, Default)]
struct ScannedBranches {
    communications: BTreeSet<CommunicationMode>,
    root_voided_by_arm: BTreeMap<String, u64>,
    leaves: Vec<DiscoveredLeafOutcome>,
    game_seeds: BTreeMap<String, u64>,
}

/// Validate `--out`, `--out-json`, `--out-text` targets do not already exist before writing.
fn resolve_output_targets(
    opts: &ReportOptions,
) -> Result<(Option<PathBuf>, Option<PathBuf>), EvalError> {
    let json_target = opts
        .out_json_path
        .clone()
        .or_else(|| opts.out_dir.as_ref().map(|d| d.join("report.json")));
    let text_target = opts
        .out_text_path
        .clone()
        .or_else(|| opts.out_dir.as_ref().map(|d| d.join("report.txt")));

    for path_opt in [&json_target, &text_target] {
        if let Some(p) = path_opt
            && p.exists()
        {
            return Err(EvalError::Usage(format!(
                "refusing to overwrite existing write-once report output file {}",
                p.display()
            )));
        }
    }
    Ok((json_target, text_target))
}

fn scan_branch_dir_recursive(dir: &Path, acc: &mut ScannedBranches) -> Result<(), EvalError> {
    let outcome_path = dir.join("outcome.json");
    let manifest_path = dir.join("manifest.json");
    let summary_path = dir.join("branch_summary.json");

    if outcome_path.is_file() {
        let out_raw = fs::read_to_string(&outcome_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", outcome_path.display())))?;
        let outcome: BranchArmOutcome = parse_json_prose_safe(&out_raw, &outcome_path)?;

        if !manifest_path.is_file() {
            return Err(EvalError::CheckpointNotFound(format!(
                "branch arm outcome {} is missing companion manifest.json",
                outcome_path.display()
            )));
        }
        let man_raw = fs::read_to_string(&manifest_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", manifest_path.display())))?;
        let arm_manifest: EvalManifest = parse_json_prose_safe(&man_raw, &manifest_path)?;

        if outcome.arm != arm_manifest.arm
            || outcome.source_game_id != arm_manifest.game_id
            || outcome.table_id != arm_manifest.table_id
            || outcome.communication != arm_manifest.communication
            || outcome.decision.communication != outcome.communication
            || outcome.decision.arm != outcome.arm
            || outcome.decision.game_id != outcome.source_game_id
            || outcome.decision.table_id != outcome.table_id
            || outcome.decision.day != outcome.day
            || outcome.decision.seat != outcome.focal_seat
        {
            return Err(EvalError::IncompatibleEvalSetup(format!(
                "branch outcome metadata mismatch between {} and {}",
                outcome_path.display(),
                manifest_path.display()
            )));
        }
        if usize::from(outcome.focal_seat) >= outcome.receipt.pbrs_deltas.len() {
            return Err(EvalError::SchemaValidation(format!(
                "outcome {} focal_seat {} out of pbrs_deltas bounds ({})",
                outcome_path.display(),
                outcome.focal_seat,
                outcome.receipt.pbrs_deltas.len()
            )));
        }
        if let Some(&prev_seed) = acc.game_seeds.get(&outcome.source_game_id) {
            if prev_seed != arm_manifest.seed {
                return Err(EvalError::IncompatibleEvalSetup(format!(
                    "conflicting seeds ({prev_seed} vs {}) for source_game_id '{}'",
                    arm_manifest.seed, outcome.source_game_id
                )));
            }
        } else {
            acc.game_seeds
                .insert(outcome.source_game_id.clone(), arm_manifest.seed);
        }

        acc.communications.insert(outcome.communication);
        let is_voided = arm_manifest.voided
            || arm_manifest
                .voided_games_by_arm
                .get(outcome.arm.as_str())
                .copied()
                .unwrap_or(0)
                > 0;
        let state_id = format!(
            "{}-day-{:02}-seat-{}",
            outcome.source_game_id, outcome.day, outcome.focal_seat
        );
        let mut sorted_seats = arm_manifest.seats.clone();
        sorted_seats.sort_by_key(|s| s.seat);
        let seat_signature: Vec<(String, String)> = sorted_seats
            .into_iter()
            .map(|s| (s.backend, s.model))
            .collect();
        acc.leaves.push(DiscoveredLeafOutcome {
            state_id,
            seed: arm_manifest.seed,
            table_id: arm_manifest.table_id,
            seat_signature,
            branch_dir: dir.to_path_buf(),
            outcome,
            is_voided,
        });
        return Ok(());
    }

    if summary_path.is_file() {
        let sum_raw = fs::read_to_string(&summary_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", summary_path.display())))?;
        let summary: BranchSummary = parse_json_prose_safe(&sum_raw, &summary_path)?;
        for (arm_key, &count) in &summary.voided_games_by_arm {
            let entry = acc.root_voided_by_arm.entry(arm_key.clone()).or_insert(0);
            *entry = entry.saturating_add(count);
        }
    }

    if manifest_path.is_file() {
        let man_raw = fs::read_to_string(&manifest_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", manifest_path.display())))?;
        if let Ok(branch_man) = parse_json_prose_safe::<BranchManifest>(&man_raw, &manifest_path) {
            acc.communications.insert(branch_man.communication);
            if !summary_path.is_file() {
                for (arm_key, &count) in &branch_man.voided_games_by_arm {
                    let entry = acc.root_voided_by_arm.entry(arm_key.clone()).or_insert(0);
                    *entry = entry.saturating_add(count);
                }
            }
        }
    }

    let mut subdirs = Vec::new();
    let entries = fs::read_dir(dir)
        .map_err(|e| EvalError::CheckpointNotFound(format!("read {}: {e}", dir.display())))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| EvalError::Io(format!("read dir entry: {e}")))?;
        let ft = entry
            .file_type()
            .map_err(|e| EvalError::Io(format!("inspect entry type: {e}")))?;
        if ft.is_dir() {
            subdirs.push(entry.path());
        }
    }
    subdirs.sort();
    for sub in subdirs {
        let skip = sub
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                matches!(
                    name,
                    "relay" | "to-seat" | "from-seat" | "receipts" | "checkpoints" | "decisions"
                )
            });
        if !skip {
            scan_branch_dir_recursive(&sub, acc)?;
        }
    }
    Ok(())
}

fn derive_report_rng(
    domain: &[u8],
    seed: u64,
    metric: &str,
    arm_a: EvalArm,
    arm_b: EvalArm,
) -> PolicyChaChaRng {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(seed.to_le_bytes());
    hasher.update(metric.as_bytes());
    hasher.update([0_u8]);
    hasher.update(arm_a.as_str().as_bytes());
    hasher.update([0_u8]);
    hasher.update(arm_b.as_str().as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    PolicyChaChaRng::from_seed_bytes(digest)
}

/// Compute type-7 quantile (`0.0 <= p <= 1.0`) from a slice sorted via `f64::total_cmp`.
fn sorted_quantile_type7(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    debug_assert!(n > 0);
    if n == 1 {
        return sorted[0];
    }
    let pos = p * ((n - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// Compute exact (when `1 <= G <= 20`) or seeded Monte Carlo two-sided paired sign-flip p-value
/// and seeded studentized cluster bootstrap interval (`ci_level = 0.95`) over `seed_diffs`.
///
/// Replicates inside a seed are expected to already be aggregated into one cluster mean `D_g`
/// per independent seed before calling this function.
#[allow(clippy::too_many_arguments)]
pub fn compute_pairwise_contrast_from_seed_diffs(
    mut seed_diffs: Vec<SeedClusterDiff>,
    metric: &str,
    arm_a: EvalArm,
    arm_b: EvalArm,
    n_paired_states: usize,
    mean_state_diff: Option<f64>,
    bootstrap_seed: u64,
    bootstrap_samples: usize,
) -> ReportPairwiseContrast {
    seed_diffs.sort_by_key(|s| s.seed);
    let g = seed_diffs.len();
    if g == 0 {
        return ReportPairwiseContrast {
            metric: metric.to_owned(),
            arm_a,
            arm_b,
            n_paired_seeds: 0,
            n_paired_states,
            mean_seed_diff: None,
            mean_state_diff,
            se_seed_diff: None,
            sign_flip_p_two_sided: None,
            sign_flip_method: "insufficient_seeds".to_owned(),
            bootstrap_samples_requested: bootstrap_samples,
            bootstrap_valid_draws: 0,
            bootstrap_degenerate_draws: 0,
            ci_level: DEFAULT_REPORT_CI_LEVEL,
            studentized_ci_low: None,
            studentized_ci_high: None,
            seed_diffs,
        };
    }

    let d_vals: Vec<f64> = seed_diffs.iter().map(|s| s.mean_diff).collect();
    let total_sum: f64 = d_vals.iter().copied().sum();
    let bar_d = total_sum / (g as f64);

    let se = if g >= 2 {
        let mut sq_sum = 0.0_f64;
        for &d in &d_vals {
            let delta = d - bar_d;
            sq_sum += delta * delta;
        }
        let sample_var = sq_sum / ((g - 1) as f64);
        Some((sample_var / (g as f64)).sqrt())
    } else {
        None
    };

    // Paired sign-flip test across the `G` independent seed cluster means.
    let obs_abs = total_sum.abs();
    let (sign_flip_p_two_sided, sign_flip_method) = if g <= EXACT_SIGN_FLIP_MAX_SEEDS {
        let n_perms = 1_u64 << g;
        let tol = 1e-12_f64 * obs_abs;
        let p = if obs_abs == 0.0 {
            1.0
        } else {
            let mut exceed = 0_u64;
            for mask in 0..n_perms {
                let mut flipped_sum = 0.0_f64;
                for (i, &val) in d_vals.iter().enumerate() {
                    if ((mask >> i) & 1) == 1 {
                        flipped_sum -= val;
                    } else {
                        flipped_sum += val;
                    }
                }
                if flipped_sum.abs() + tol >= obs_abs {
                    exceed += 1;
                }
            }
            (exceed as f64) / (n_perms as f64)
        };
        (Some(p), "exact".to_owned())
    } else {
        let p = if obs_abs == 0.0 {
            1.0
        } else {
            let tol = 1e-12_f64 * obs_abs;
            let mut rng = derive_report_rng(
                REPORT_SIGN_FLIP_RNG_DOMAIN,
                bootstrap_seed,
                metric,
                arm_a,
                arm_b,
            );
            let mut exceed = 0_usize;
            for _ in 0..bootstrap_samples {
                let mut flipped_sum = 0.0_f64;
                for &val in &d_vals {
                    if (rng.next_u64() & 1) == 1 {
                        flipped_sum -= val;
                    } else {
                        flipped_sum += val;
                    }
                }
                if flipped_sum.abs() + tol >= obs_abs {
                    exceed += 1;
                }
            }
            ((1 + exceed) as f64) / ((1 + bootstrap_samples) as f64)
        };
        (Some(p), "monte_carlo".to_owned())
    };

    // Seeded studentized cluster bootstrap confidence interval over `G` seed clusters.
    let mut t_stats = Vec::with_capacity(bootstrap_samples);
    let mut degenerate_draws = 0_usize;
    let (ci_low, ci_high) = if let Some(se_obs) = se
        && se_obs > 0.0
    {
        let mut rng = derive_report_rng(
            REPORT_BOOTSTRAP_RNG_DOMAIN,
            bootstrap_seed,
            metric,
            arm_a,
            arm_b,
        );
        let se_floor = 1e-15_f64 * se_obs;
        let mut resampled = Vec::with_capacity(g);
        for _ in 0..bootstrap_samples {
            resampled.clear();
            let mut sum_star = 0.0_f64;
            for _ in 0..g {
                let idx = rng.gen_index(g);
                let val = d_vals[idx];
                resampled.push(val);
                sum_star += val;
            }
            let bar_star = sum_star / (g as f64);
            let mut sq_star = 0.0_f64;
            for &val in &resampled {
                let delta = val - bar_star;
                sq_star += delta * delta;
            }
            let se_star = ((sq_star / ((g - 1) as f64)) / (g as f64)).sqrt();
            if !se_star.is_finite() || se_star <= se_floor {
                degenerate_draws += 1;
                continue;
            }
            t_stats.push((bar_star - bar_d) / se_star);
        }
        if t_stats.len() >= 2 {
            t_stats.sort_by(f64::total_cmp);
            let alpha_half = (1.0 - DEFAULT_REPORT_CI_LEVEL) / 2.0;
            let q_low = sorted_quantile_type7(&t_stats, alpha_half);
            let q_high = sorted_quantile_type7(&t_stats, 1.0 - alpha_half);
            (Some(bar_d - q_high * se_obs), Some(bar_d - q_low * se_obs))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    ReportPairwiseContrast {
        metric: metric.to_owned(),
        arm_a,
        arm_b,
        n_paired_seeds: g,
        n_paired_states,
        mean_seed_diff: Some(bar_d),
        mean_state_diff,
        se_seed_diff: se,
        sign_flip_p_two_sided,
        sign_flip_method,
        bootstrap_samples_requested: bootstrap_samples,
        bootstrap_valid_draws: t_stats.len(),
        bootstrap_degenerate_draws: degenerate_draws,
        ci_level: DEFAULT_REPORT_CI_LEVEL,
        studentized_ci_low: ci_low,
        studentized_ci_high: ci_high,
        seed_diffs,
    }
}

fn aggregate_metric_contrast(
    metric: &str,
    arm_a: EvalArm,
    arm_b: EvalArm,
    obs_by_state: &BTreeMap<(String, u64, EvalArm), Vec<f64>>,
    state_to_seed: &BTreeMap<String, u64>,
    bootstrap_seed: u64,
    bootstrap_samples: usize,
) -> Option<ReportPairwiseContrast> {
    let mut paired_by_seed: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    let mut total_state_diff = 0.0_f64;
    let mut n_paired_states = 0_usize;

    for (state_id, &seed) in state_to_seed {
        let Some(vals_a) = obs_by_state.get(&(state_id.clone(), seed, arm_a)) else {
            continue;
        };
        let Some(vals_b) = obs_by_state.get(&(state_id.clone(), seed, arm_b)) else {
            continue;
        };
        if vals_a.is_empty() || vals_b.is_empty() {
            continue;
        }
        let mean_a = vals_a.iter().copied().sum::<f64>() / (vals_a.len() as f64);
        let mean_b = vals_b.iter().copied().sum::<f64>() / (vals_b.len() as f64);
        let diff = mean_b - mean_a;
        paired_by_seed.entry(seed).or_default().push(diff);
        total_state_diff += diff;
        n_paired_states += 1;
    }

    if n_paired_states == 0 {
        return None;
    }

    let seed_diffs: Vec<SeedClusterDiff> = paired_by_seed
        .into_iter()
        .map(|(seed, diffs)| {
            let n = diffs.len();
            let mean_diff = diffs.iter().copied().sum::<f64>() / (n as f64);
            SeedClusterDiff {
                seed,
                n_paired_states: n,
                mean_diff,
            }
        })
        .collect();
    let mean_state_diff = Some(total_state_diff / (n_paired_states as f64));

    Some(compute_pairwise_contrast_from_seed_diffs(
        seed_diffs,
        metric,
        arm_a,
        arm_b,
        n_paired_states,
        mean_state_diff,
        bootstrap_seed,
        bootstrap_samples,
    ))
}

fn append_aligned_table<const N: usize>(
    out: &mut String,
    headers: [&str; N],
    left_align: [bool; N],
    rows: &[[String; N]],
) {
    let mut widths = headers.map(str::len);
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    let write_row = |buf: &mut String, cells: [&str; N]| {
        for (i, &cell) in cells.iter().enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            let width = widths[i];
            if left_align[i] {
                let _ = write!(buf, "{cell:<width$}");
            } else {
                let _ = write!(buf, "{cell:>width$}");
            }
        }
        buf.push('\n');
    };
    write_row(out, headers);
    for row in rows {
        let cells = std::array::from_fn(|i| row[i].as_str());
        write_row(out, cells);
    }
}

fn format_arms_list(arms: &[EvalArm]) -> String {
    if arms.is_empty() {
        "-".to_owned()
    } else {
        arms.iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn mean_f64_slice(vals: &[f64]) -> Option<f64> {
    (!vals.is_empty()).then(|| vals.iter().copied().sum::<f64>() / (vals.len() as f64))
}

#[derive(Default)]
struct TriggerCallAccum {
    n_calls: u64,
    wall_sum: f64,
    wall_count: u64,
    prompt_sum: u128,
    prompt_count: u64,
    comp_sum: u128,
    comp_count: u64,
}

fn collect_leaf_relay_round_diagnostics(
    branch_dir: &Path,
    dec: &EvalDecisionRecord,
    trigger_accums: &mut BTreeMap<String, TriggerCallAccum>,
    n_finish_reason_length: &mut u64,
) {
    let day_str = format!("{:02}", dec.day);
    let relay_dir = branch_dir.join("relay");
    if !relay_dir.is_dir() {
        return;
    }

    let mut resv_ids: BTreeSet<String> = BTreeSet::new();
    let calls_path = relay_dir.join("calls.jsonl");
    if calls_path.is_file()
        && let Ok(raw) = fs::read_to_string(&calls_path)
    {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(entry) = parse_json_prose_safe::<CallLogEntry>(trimmed, &calls_path) else {
                continue;
            };
            if entry.day != day_str
                || entry.round != dec.round
                || !entry.guild.eq_ignore_ascii_case(&dec.guild)
            {
                continue;
            }
            if let Some(ref rid) = entry.reservation_id {
                resv_ids.insert(rid.clone());
            }
            if entry.outcome == "RESERVED" || entry.outcome == "CAP_REACHED" {
                continue;
            }
            let acc = trigger_accums.entry(entry.trigger).or_default();
            acc.n_calls = acc.n_calls.saturating_add(1);
            if let Some(w) = entry.wall_secs.filter(|w| w.is_finite()) {
                acc.wall_sum += w;
                acc.wall_count = acc.wall_count.saturating_add(1);
            }
            if let Some(pt) = entry.prompt_tokens {
                acc.prompt_sum = acc.prompt_sum.saturating_add(u128::from(pt));
                acc.prompt_count = acc.prompt_count.saturating_add(1);
            }
            if let Some(ct) = entry.completion_tokens {
                acc.comp_sum = acc.comp_sum.saturating_add(u128::from(ct));
                acc.comp_count = acc.comp_count.saturating_add(1);
            }
        }
    }

    let seats_dir = relay_dir.join("seats");
    if seats_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&seats_dir)
    {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(fname) = name_os.to_str() else {
                continue;
            };
            if !fname.contains(".http-reply-round-") || !fname.ends_with(".json") {
                continue;
            }
            let path = entry.path();
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(rec) = parse_json_slice_prose_safe::<SavedHttpReplyRecord>(&bytes, &path) else {
                continue;
            };
            if rec.day != day_str
                || rec.round != dec.round
                || !rec.guild.eq_ignore_ascii_case(&dec.guild)
            {
                continue;
            }
            if !resv_ids.is_empty() && !resv_ids.contains(&rec.reservation_id) {
                continue;
            }
            if rec.status != 200 || rec.is_late {
                continue;
            }
            let Ok(body_val) = parse_json_prose_safe::<serde_json::Value>(&rec.body, &path) else {
                continue;
            };
            if !body_val.get("error").is_none_or(serde_json::Value::is_null) {
                continue;
            }
            let is_length = body_val
                .get("choices")
                .and_then(serde_json::Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("finish_reason"))
                .and_then(serde_json::Value::as_str)
                == Some("length");
            if is_length {
                *n_finish_reason_length = n_finish_reason_length.saturating_add(1);
            }
        }
    }
}

#[derive(Default)]
struct JoinedArmAccum {
    prescreened_excluded: usize,
    rev_gain_sum: f64,
    rev_gain_count: usize,
    reasoning_sum: u128,
    reasoning_count: usize,
    honoured_sum: u64,
    applicable_sum: u64,
}

#[derive(Default)]
struct SeedRotationAccum {
    valid_arms: BTreeSet<EvalArm>,
    voided_arms: BTreeSet<EvalArm>,
    matched_game_ids: BTreeSet<String>,
}

#[derive(Clone, Copy)]
struct CoverageLeafView<'a> {
    seed: u64,
    table_id: u64,
    source_game_id: &'a str,
    branch_dir: &'a Path,
    arm: EvalArm,
    seat_signature: &'a [(String, String)],
    is_voided: bool,
}

fn build_seed_block_coverage(
    manifest: &SeedBlockManifest,
    leaves: &[DiscoveredLeafOutcome],
    evaluated_arms: &[EvalArm],
) -> SeedBlockCoverageSummary {
    let views: Vec<CoverageLeafView<'_>> = leaves
        .iter()
        .map(|l| CoverageLeafView {
            seed: l.seed,
            table_id: l.table_id,
            source_game_id: &l.outcome.source_game_id,
            branch_dir: &l.branch_dir,
            arm: l.outcome.arm,
            seat_signature: &l.seat_signature,
            is_voided: l.is_voided,
        })
        .collect();
    build_seed_block_coverage_from_views(manifest, &views, evaluated_arms)
}

fn build_seed_block_coverage_from_views(
    manifest: &SeedBlockManifest,
    leaves: &[CoverageLeafView<'_>],
    evaluated_arms: &[EvalArm],
) -> SeedBlockCoverageSummary {
    let mut block_by_key: BTreeMap<(u64, u64), usize> = BTreeMap::new();
    let mut expected_sigs: Vec<Vec<Vec<(String, String)>>> =
        Vec::with_capacity(manifest.blocks.len());
    let mut cell_accum: Vec<Vec<SeedRotationAccum>> = Vec::with_capacity(manifest.blocks.len());

    for (b_idx, block) in manifest.blocks.iter().enumerate() {
        block_by_key.insert((block.seed, block.table_id), b_idx);
        let mut sigs_for_block = Vec::with_capacity(block.games.len());
        let mut accs_for_block = Vec::with_capacity(block.games.len());
        for game in &block.games {
            let sig: Vec<(String, String)> = game
                .seat_entrants
                .iter()
                .filter_map(|&entrant_idx| {
                    manifest
                        .entrants
                        .get(usize::from(entrant_idx))
                        .map(|e| (e.backend.clone(), e.model.clone()))
                })
                .collect();
            sigs_for_block.push(sig);
            accs_for_block.push(SeedRotationAccum::default());
        }
        expected_sigs.push(sigs_for_block);
        cell_accum.push(accs_for_block);
    }

    let mut leaf_indices: Vec<usize> = (0..leaves.len()).collect();
    leaf_indices.sort_by(|&a, &b| {
        let la = &leaves[a];
        let lb = &leaves[b];
        (
            la.seed,
            la.table_id,
            la.source_game_id,
            la.branch_dir.as_os_str(),
            la.arm,
        )
            .cmp(&(
                lb.seed,
                lb.table_id,
                lb.source_game_id,
                lb.branch_dir.as_os_str(),
                lb.arm,
            ))
    });

    let mut leaf_candidates: Vec<Option<(usize, Vec<usize>)>> = vec![None; leaves.len()];
    let mut assignments: Vec<Option<(usize, usize)>> = vec![None; leaves.len()];
    let mut game_id_rot: BTreeMap<(usize, String), usize> = BTreeMap::new();
    let mut used_rots: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();

    // Pass 1: assign unique seat-signature matches and explicit `rot-<r>` path-hinted matches
    // before falling back to first-free slots in Pass 2.
    for &idx in &leaf_indices {
        let leaf = &leaves[idx];
        let Some(&b_idx) = block_by_key.get(&(leaf.seed, leaf.table_id)) else {
            continue;
        };
        let candidates: Vec<usize> = expected_sigs[b_idx]
            .iter()
            .enumerate()
            .filter_map(|(r_idx, sig)| (sig.as_slice() == leaf.seat_signature).then_some(r_idx))
            .collect();
        if candidates.is_empty() {
            continue;
        }
        if candidates.len() == 1 {
            let rot_idx = candidates[0];
            used_rots.entry(b_idx).or_default().insert(rot_idx);
            game_id_rot
                .entry((b_idx, leaf.source_game_id.to_owned()))
                .or_insert(rot_idx);
            assignments[idx] = Some((b_idx, rot_idx));
            continue;
        }
        let block_games = &manifest.blocks[b_idx].games;
        let path_hits: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&c_idx| {
                let tag = format!("rot-{}", block_games[c_idx].rotation_index);
                leaf.branch_dir
                    .components()
                    .any(|comp| comp.as_os_str() == std::ffi::OsStr::new(&tag))
            })
            .collect();
        if path_hits.len() == 1 {
            let rot_idx = path_hits[0];
            used_rots.entry(b_idx).or_default().insert(rot_idx);
            game_id_rot
                .entry((b_idx, leaf.source_game_id.to_owned()))
                .or_insert(rot_idx);
            assignments[idx] = Some((b_idx, rot_idx));
        } else {
            leaf_candidates[idx] = Some((b_idx, candidates));
        }
    }

    // Pass 2: group remaining ambiguous leaves by `(block, source_game_id)` into unclaimed slots.
    for &idx in &leaf_indices {
        if assignments[idx].is_some() {
            continue;
        }
        let Some((b_idx, ref candidates)) = leaf_candidates[idx] else {
            continue;
        };
        let leaf = &leaves[idx];
        let picked =
            if let Some(&prev_rot) = game_id_rot.get(&(b_idx, leaf.source_game_id.to_owned())) {
                Some(prev_rot)
            } else {
                let used = used_rots.entry(b_idx).or_default();
                let chosen = candidates
                    .iter()
                    .copied()
                    .find(|c_idx| !used.contains(c_idx));
                if let Some(rot_idx) = chosen {
                    used.insert(rot_idx);
                    game_id_rot.insert((b_idx, leaf.source_game_id.to_owned()), rot_idx);
                }
                chosen
            };
        if let Some(rot_idx) = picked {
            assignments[idx] = Some((b_idx, rot_idx));
        }
    }

    let mut unmatched_leaf_outcomes = 0_usize;
    for idx in leaf_indices {
        let leaf = &leaves[idx];
        let Some((b_idx, matched_rot)) = assignments[idx] else {
            unmatched_leaf_outcomes += 1;
            continue;
        };
        let cell = &mut cell_accum[b_idx][matched_rot];
        cell.matched_game_ids.insert(leaf.source_game_id.to_owned());
        if leaf.is_voided {
            cell.voided_arms.insert(leaf.arm);
        } else {
            cell.valid_arms.insert(leaf.arm);
        }
    }

    let mut rotations = Vec::new();
    let mut expected_rotations = 0_usize;
    let mut observed_rotations = 0_usize;
    let mut complete_rotations = 0_usize;
    let mut incomplete_rotations = 0_usize;
    let mut voided_rotations = 0_usize;
    let mut missing_rotations = 0_usize;

    for (b_idx, block) in manifest.blocks.iter().enumerate() {
        for (r_idx, game) in block.games.iter().enumerate() {
            expected_rotations += 1;
            let cell = &cell_accum[b_idx][r_idx];
            let observed_valid_arms: Vec<EvalArm> = cell.valid_arms.iter().copied().collect();
            let observed_voided_arms: Vec<EvalArm> = cell.voided_arms.iter().copied().collect();
            let missing_arms: Vec<EvalArm> = evaluated_arms
                .iter()
                .copied()
                .filter(|arm| !cell.valid_arms.contains(arm))
                .collect();
            let matched_game_ids: Vec<String> = cell.matched_game_ids.iter().cloned().collect();

            let status = if observed_valid_arms.is_empty() && observed_voided_arms.is_empty() {
                missing_rotations += 1;
                "missing"
            } else {
                observed_rotations += 1;
                if !observed_voided_arms.is_empty() {
                    voided_rotations += 1;
                    if observed_valid_arms.is_empty() {
                        "voided"
                    } else {
                        "partially_voided"
                    }
                } else if !evaluated_arms.is_empty() && missing_arms.is_empty() {
                    complete_rotations += 1;
                    "complete"
                } else {
                    incomplete_rotations += 1;
                    "incomplete"
                }
            };

            rotations.push(SeedBlockRotationCoverage {
                seed: block.seed,
                table_id: block.table_id,
                rotation_index: game.rotation_index,
                expected_game_dir: game.game_dir.clone(),
                observed_valid_arms,
                observed_voided_arms,
                missing_arms,
                matched_game_ids,
                status: status.to_owned(),
            });
        }
    }

    SeedBlockCoverageSummary {
        expected_blocks: manifest.blocks.len(),
        expected_rotations,
        observed_rotations,
        complete_rotations,
        incomplete_rotations,
        voided_rotations,
        missing_rotations,
        unmatched_leaf_outcomes,
        rotations,
    }
}

/// Format an [`EvalBranchReport`] as an aligned plain-text summary table.
#[must_use]
pub fn render_report_text(report: &EvalBranchReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "MERCHANT LEAGUE EVAL REPORT (communication={}, seeds={}, states={}, bootstrap_samples={}, units=milli-CRED)",
        report.communication.as_str(),
        report.n_seeds,
        report.n_states,
        report.bootstrap_samples
    );
    let _ = writeln!(
        out,
        "wrong_part_refusals: delivered={}/{} ({:.4}) all_rounds={}/{} ({:.4})",
        report.wrong_part_refusals.delivered_wrong_part_refusals,
        report.wrong_part_refusals.delivered_model_replies,
        report.wrong_part_refusals.wrong_part_rate_delivered,
        report.wrong_part_refusals.total_wrong_part_refusals,
        report.wrong_part_refusals.total_model_rounds,
        report.wrong_part_refusals.wrong_part_rate_all_rounds
    );
    let _ = writeln!(out, "\nARMS & VOIDED GAMES");
    let arm_rows: Vec<[String; 12]> = report
        .arms
        .iter()
        .map(|row| {
            let pbrs = row
                .mean_pbrs_delta
                .map_or_else(|| "NA".to_owned(), |v| format!("{v:.3}"));
            let ev = row
                .mean_ev_total_equity
                .map_or_else(|| "NA".to_owned(), |v| format!("{v:.3}"));
            let norm = row
                .mean_score_norm
                .map_or_else(|| "NA".to_owned(), |v| format!("{v:.4}"));
            [
                row.arm.as_str().to_owned(),
                row.n_valid_outcomes.to_string(),
                row.n_voided_outcomes.to_string(),
                row.voided_games.to_string(),
                row.n_seeds.to_string(),
                row.n_no_reply.to_string(),
                row.n_reply_refusals.to_string(),
                row.n_bundle_rejections.to_string(),
                row.n_schema_commit_recoveries.to_string(),
                pbrs,
                ev,
                norm,
            ]
        })
        .collect();
    append_aligned_table(
        &mut out,
        [
            "arm",
            "valid",
            "voided",
            "vgames",
            "seeds",
            "no_reply",
            "refusals",
            "bundle_rej",
            "schema_cmt",
            "mean_pbrs",
            "mean_ev",
            "score_norm",
        ],
        [
            true, false, false, false, false, false, false, false, false, false, false, false,
        ],
        &arm_rows,
    );

    let _ = writeln!(out, "\nREFUSALS & NO_REPLY BREAKDOWN");
    let refusal_rows: Vec<[String; 12]> = report
        .arms
        .iter()
        .map(|row| {
            let wrong_part = row
                .refusal_counts
                .talk_reply_has_orders
                .saturating_add(row.refusal_counts.act_reply_has_messages);
            [
                row.arm.as_str().to_owned(),
                row.n_no_reply.to_string(),
                row.n_no_reply_schema_invalid.to_string(),
                row.n_no_reply_wrong_round.to_string(),
                row.n_no_reply_transport_or_blank.to_string(),
                row.refusal_counts.act_reply_invalid.to_string(),
                row.refusal_counts.talk_reply_invalid.to_string(),
                row.refusal_counts.reply_schema_invalid.to_string(),
                wrong_part.to_string(),
                row.refusal_counts.message_recipient_invalid.to_string(),
                row.n_market_actions_parse_refused.to_string(),
                row.refusal_counts.refused_bundles.to_string(),
            ]
        })
        .collect();
    append_aligned_table(
        &mut out,
        [
            "arm",
            "no_reply",
            "nr_schema",
            "nr_wrong_rnd",
            "nr_transport",
            "act_inv",
            "talk_inv",
            "schema_inv",
            "wrong_part",
            "msg_rcpt",
            "ma_inv",
            "bundle_rej",
        ],
        [
            true, false, false, false, false, false, false, false, false, false, false, false,
        ],
        &refusal_rows,
    );

    let _ = writeln!(out, "\nLATENCY & TOKEN DIAGNOSTICS");
    let fmt_opt = |v: Option<f64>, prec: usize| -> String {
        v.map_or_else(|| "NA".to_owned(), |x| format!("{x:.prec$}"))
    };
    let latency_rows: Vec<[String; 9]> = report
        .arms
        .iter()
        .map(|row| {
            [
                row.arm.as_str().to_owned(),
                fmt_opt(row.mean_wall_secs, 3),
                fmt_opt(row.p95_wall_secs, 3),
                fmt_opt(row.mean_wall_secs_delivered, 3),
                fmt_opt(row.mean_wall_secs_no_reply, 3),
                fmt_opt(row.mean_attempts, 2),
                fmt_opt(row.mean_prompt_tokens, 1),
                fmt_opt(row.mean_completion_tokens, 1),
                row.n_finish_reason_length.to_string(),
            ]
        })
        .collect();
    append_aligned_table(
        &mut out,
        [
            "arm",
            "wall_mean",
            "wall_p95",
            "wall_ok",
            "wall_nr",
            "attempts",
            "prompt_tok",
            "comp_tok",
            "len_clip",
        ],
        [true, false, false, false, false, false, false, false, false],
        &latency_rows,
    );

    let has_triggers = report
        .arms
        .iter()
        .any(|row| !row.round_diagnostics_by_trigger.is_empty());
    if has_triggers {
        let _ = writeln!(out, "\nPER-TRIGGER CALL BREAKDOWN");
        let mut trigger_rows: Vec<[String; 6]> = Vec::new();
        for row in &report.arms {
            let mut entries: Vec<(&String, &TriggerCallDiagnostics)> =
                row.round_diagnostics_by_trigger.iter().collect();
            entries.sort_by(|(a, _), (b, _)| {
                let rank = |t: &str| match t {
                    "turn" => 0_u8,
                    "tool_followup" => 1_u8,
                    "schema_commit" => 2_u8,
                    _ => 3_u8,
                };
                rank(a.as_str())
                    .cmp(&rank(b.as_str()))
                    .then_with(|| a.cmp(b))
            });
            for (trigger, stats) in entries {
                trigger_rows.push([
                    row.arm.as_str().to_owned(),
                    trigger.clone(),
                    stats.n_calls.to_string(),
                    fmt_opt(stats.mean_wall_secs, 3),
                    fmt_opt(stats.mean_prompt_tokens, 1),
                    fmt_opt(stats.mean_completion_tokens, 1),
                ]);
            }
        }
        append_aligned_table(
            &mut out,
            [
                "arm",
                "trigger",
                "calls",
                "wall_mean",
                "prompt_tok",
                "comp_tok",
            ],
            [true, true, false, false, false, false],
            &trigger_rows,
        );
    }

    let has_joined = report.arms.iter().any(|row| {
        row.n_prescreened_excluded > 0
            || row.mean_ev_total_equity.is_some()
            || row.mean_score_norm.is_some()
            || row.mean_regret_equity.is_some()
            || row.mean_sensitivity_indep_percentile.is_some()
            || row.mean_revision_gain_ev.is_some()
            || row.mean_reasoning_chars.is_some()
            || row.honour_rate.is_some()
    });
    if has_joined {
        let _ = writeln!(out, "\nJOINED SCORING & MECHANISMS");
        let joined_rows: Vec<[String; 7]> = report
            .arms
            .iter()
            .map(|row| {
                [
                    row.arm.as_str().to_owned(),
                    row.n_prescreened_excluded.to_string(),
                    row.mean_regret_equity
                        .map_or_else(|| "NA".to_owned(), |v| format!("{v:.3}")),
                    row.mean_sensitivity_indep_percentile
                        .map_or_else(|| "NA".to_owned(), |v| format!("{v:.2}")),
                    row.mean_revision_gain_ev
                        .map_or_else(|| "NA".to_owned(), |v| format!("{v:.3}")),
                    row.mean_reasoning_chars
                        .map_or_else(|| "NA".to_owned(), |v| format!("{v:.1}")),
                    row.honour_rate
                        .map_or_else(|| "NA".to_owned(), |v| format!("{v:.4}")),
                ]
            })
            .collect();
        append_aligned_table(
            &mut out,
            [
                "arm",
                "prescr",
                "mean_regret",
                "pct_rank",
                "rev_gain_ev",
                "reason_ch",
                "honour",
            ],
            [true, false, false, false, false, false, false],
            &joined_rows,
        );
    }

    if let Some(ref cov) = report.seed_block_coverage {
        let _ = writeln!(
            out,
            "\nSEED-BLOCK COVERAGE (blocks={}, expected={}, complete={}, incomplete={}, voided={}, missing={}, unmatched={})",
            cov.expected_blocks,
            cov.expected_rotations,
            cov.complete_rotations,
            cov.incomplete_rotations,
            cov.voided_rotations,
            cov.missing_rotations,
            cov.unmatched_leaf_outcomes
        );
        let cov_rows: Vec<[String; 7]> = cov
            .rotations
            .iter()
            .map(|r| {
                [
                    r.seed.to_string(),
                    r.table_id.to_string(),
                    format!("rot-{}", r.rotation_index),
                    r.status.clone(),
                    format_arms_list(&r.observed_valid_arms),
                    format_arms_list(&r.observed_voided_arms),
                    format_arms_list(&r.missing_arms),
                ]
            })
            .collect();
        append_aligned_table(
            &mut out,
            [
                "seed",
                "table_id",
                "rot",
                "status",
                "valid_arms",
                "voided_arms",
                "missing_arms",
            ],
            [false, false, true, true, true, true, true],
            &cov_rows,
        );
    }

    let _ = writeln!(out, "\nPAIRWISE SEED-CLUSTER CONTRASTS (arm_b - arm_a)");
    if report.contrasts.is_empty() {
        let _ = writeln!(out, "(none: fewer than two paired arms)");
    } else {
        let ci_header = format!("{:.0}%_studentized_ci", report.ci_level * 100.0);
        let contrast_rows: Vec<[String; 8]> = report
            .contrasts
            .iter()
            .map(|c| {
                let label = format!("{}-{}", c.arm_b.as_str(), c.arm_a.as_str());
                let mean = c
                    .mean_seed_diff
                    .map_or_else(|| "NA".to_owned(), |v| format!("{v:.4}"));
                let se = c
                    .se_seed_diff
                    .map_or_else(|| "NA".to_owned(), |v| format!("{v:.4}"));
                let pval = c
                    .sign_flip_p_two_sided
                    .map_or_else(|| "NA".to_owned(), |v| format!("{v:.5}"));
                let ci = match (c.studentized_ci_low, c.studentized_ci_high) {
                    (Some(lo), Some(hi)) => format!("[{lo:.4}, {hi:.4}]"),
                    _ => "NA".to_owned(),
                };
                [
                    c.metric.clone(),
                    label,
                    c.n_paired_seeds.to_string(),
                    c.n_paired_states.to_string(),
                    mean,
                    se,
                    pval,
                    ci,
                ]
            })
            .collect();
        append_aligned_table(
            &mut out,
            [
                "metric",
                "contrast",
                "seeds",
                "states",
                "seed_diff",
                "seed_se",
                "sign_p",
                &ci_header,
            ],
            [true, true, false, false, false, false, false, false],
            &contrast_rows,
        );
    }

    let _ = writeln!(out, "\nCOLUMN NOTES (LEGEND)");
    for line in [
        "  ARMS: vgames=voided games (regent intervention);",
        "    refusals=valid outcomes with parse_failure or refusal_code;",
        "    bundle_rej=valid outcomes with rejected bundle; schema_cmt=SCHEMA_COMMIT fallback recoveries",
        "  NO_REPLY (nr_schema+nr_wrong_rnd+nr_transport=no_reply):",
        "    nr_schema=no_reply subset with REPLY_SCHEMA_INVALID/parse_failure;",
        "    nr_wrong_rnd=no_reply wrong-round payload; nr_transport=no_reply transport/timeout/blank",
        "  ALL VALID OUTCOMES: act_inv=ACT_REPLY_INVALID; talk_inv=TALK_REPLY_INVALID;",
        "    schema_inv=REPLY_SCHEMA_INVALID across all valid outcomes (vs nr_schema subset);",
        "    wrong_part=TALK_REPLY_HAS_ORDERS+ACT_REPLY_HAS_MESSAGES; msg_rcpt=MESSAGE_RECIPIENT_INVALID;",
        "    ma_inv=per-item market_actions[i] parse refusals (n_market_actions_parse_refused)",
        "  LATENCY & TOKENS: wall_mean/p95/ok/nr=decision wall_secs (all/p95/delivered/no_reply);",
        "    prompt_tok/comp_tok=mean decision prompt/completion tokens; len_clip=finish_reason==length",
    ] {
        let _ = writeln!(out, "{line}");
    }
    if has_triggers {
        let _ = writeln!(
            out,
            "  TRIGGERS: per-call relay/calls.jsonl means by trigger (turn, tool_followup, schema_commit)"
        );
    }
    if has_joined {
        for line in [
            "  JOINED: prescr=rows excluded by prescreen; mean_regret=committed_regret_equity;",
            "    pct_rank=arm-indep percentile; rev_gain_ev=revision_gain_ev_total_equity;",
            "    reason_ch=mean total_reasoning_chars; honour=sum(honoured)/sum(applicable)",
        ] {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

/// Discover branch outputs, compute seed-clustered statistics, and optionally write `report.json` / `report.txt`.
pub fn run_report(opts: &ReportOptions) -> Result<EvalReportResult, EvalError> {
    if opts.branch_dirs.is_empty() {
        return Err(EvalError::Usage(
            "`report` requires at least one `--branches <dir>` directory".to_owned(),
        ));
    }
    if opts.bootstrap_samples == 0 {
        return Err(EvalError::Usage(
            "`--bootstrap-samples` must be >= 1".to_owned(),
        ));
    }
    let (json_target, text_target) = resolve_output_targets(opts)?;

    let mut scanned = ScannedBranches::default();
    for dir in &opts.branch_dirs {
        if !dir.is_dir() {
            return Err(EvalError::CheckpointNotFound(format!(
                "`--branches` path {} does not exist or is not a directory",
                dir.display()
            )));
        }
        scan_branch_dir_recursive(dir, &mut scanned)?;
    }

    if scanned.leaves.is_empty() {
        return Err(EvalError::CheckpointNotFound(
            "no `outcome.json` branch outcomes found under `--branches`".to_owned(),
        ));
    }
    if scanned.communications.len() > 1 {
        return Err(EvalError::MixedCommunicationConditions(
            "cannot mix `talk` and `silent` branch runs in `report`".to_owned(),
        ));
    }
    let communication = scanned
        .communications
        .into_iter()
        .next()
        .unwrap_or(CommunicationMode::Talk);

    let seed_block_manifest = if let Some(ref sb_path) = opts.seed_block_path {
        let raw = fs::read_to_string(sb_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", sb_path.display())))?;
        let sb: SeedBlockManifest = parse_json_prose_safe(&raw, sb_path)?;
        if sb.schema_version != SEED_BLOCK_SCHEMA_VERSION {
            return Err(EvalError::SchemaValidation(format!(
                "unsupported seed-block manifest schema_version {} (expected {SEED_BLOCK_SCHEMA_VERSION})",
                sb.schema_version
            )));
        }
        if sb.communication != communication {
            return Err(EvalError::MixedCommunicationConditions(format!(
                "`--seed-block` communication '{}' disagrees with `--branches` '{}'",
                sb.communication.as_str(),
                communication.as_str()
            )));
        }
        Some(sb)
    } else {
        None
    };

    let mut valid_state_seed: BTreeMap<String, u64> = BTreeMap::new();
    let mut valid_state_arms: BTreeSet<(String, EvalArm)> = BTreeSet::new();
    let mut valid_outcomes_for_wrong_part = Vec::new();
    let mut evaluated_arms_set: BTreeSet<EvalArm> = BTreeSet::new();
    let mut all_valid_seeds: BTreeSet<u64> = BTreeSet::new();
    let mut all_valid_states: BTreeSet<String> = BTreeSet::new();

    // Per-arm tracking
    let mut total_count_by_arm: BTreeMap<EvalArm, usize> = BTreeMap::new();
    let mut voided_count_by_arm: BTreeMap<EvalArm, u64> = BTreeMap::new();
    let mut voided_games_distinct_by_arm: BTreeMap<EvalArm, BTreeSet<String>> = BTreeMap::new();
    let mut valid_leaves_by_arm: BTreeMap<EvalArm, Vec<&DiscoveredLeafOutcome>> = BTreeMap::new();
    let mut joined_accum_by_arm: BTreeMap<EvalArm, JoinedArmAccum> = BTreeMap::new();

    // Metric maps: `(state_id, seed, arm) -> Vec<f64>`
    let mut pbrs_by_state: BTreeMap<(String, u64, EvalArm), Vec<f64>> = BTreeMap::new();
    let mut ev_by_state: BTreeMap<(String, u64, EvalArm), Vec<f64>> = BTreeMap::new();
    let mut norm_by_state: BTreeMap<(String, u64, EvalArm), Vec<f64>> = BTreeMap::new();
    let mut regret_by_state: BTreeMap<(String, u64, EvalArm), Vec<f64>> = BTreeMap::new();
    let mut pct_by_state: BTreeMap<(String, u64, EvalArm), Vec<f64>> = BTreeMap::new();

    for leaf in &scanned.leaves {
        let arm = leaf.outcome.arm;
        evaluated_arms_set.insert(arm);
        *total_count_by_arm.entry(arm).or_insert(0) += 1;

        if leaf.is_voided {
            *voided_count_by_arm.entry(arm).or_insert(0) += 1;
            voided_games_distinct_by_arm
                .entry(arm)
                .or_default()
                .insert(leaf.outcome.source_game_id.clone());
            continue;
        }

        all_valid_seeds.insert(leaf.seed);
        all_valid_states.insert(leaf.state_id.clone());
        valid_state_seed.insert(leaf.state_id.clone(), leaf.seed);
        valid_state_arms.insert((leaf.state_id.clone(), arm));
        valid_leaves_by_arm.entry(arm).or_default().push(leaf);
        valid_outcomes_for_wrong_part.push(leaf.outcome.clone());

        let pbrs_val =
            leaf.outcome.receipt.pbrs_deltas[usize::from(leaf.outcome.focal_seat)] as f64;
        pbrs_by_state
            .entry((leaf.state_id.clone(), leaf.seed, arm))
            .or_default()
            .push(pbrs_val);
    }

    if let Some(ref joined_path) = opts.joined_path {
        let raw = fs::read_to_string(joined_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", joined_path.display())))?;
        let joined: JoinedDecisionsFile = parse_json_prose_safe(&raw, joined_path)?;
        if joined.communication != communication {
            return Err(EvalError::MixedCommunicationConditions(format!(
                "`--joined` communication '{}' disagrees with `--branches` '{}'",
                joined.communication.as_str(),
                communication.as_str()
            )));
        }
        for row in joined.rows {
            evaluated_arms_set.insert(row.arm);
            if !valid_state_arms.contains(&(row.state_id.clone(), row.arm)) {
                continue;
            }
            let acc = joined_accum_by_arm.entry(row.arm).or_default();
            if row.excluded_by_prescreen {
                acc.prescreened_excluded += 1;
                continue;
            }
            let Some(&seed) = valid_state_seed.get(&row.state_id) else {
                continue;
            };
            let key = (row.state_id.clone(), seed, row.arm);
            ev_by_state
                .entry(key.clone())
                .or_default()
                .push(row.committed_ev_total_equity);
            if !row.degenerate_flat_set
                && let Some(norm) = row.committed_score_norm
            {
                norm_by_state.entry(key.clone()).or_default().push(norm);
            }
            regret_by_state
                .entry(key.clone())
                .or_default()
                .push(row.committed_regret_equity);
            if let Some(pct) = row.committed_sensitivity_indep_percentile {
                pct_by_state.entry(key).or_default().push(pct);
            }
            if let Some(rev_ev) = row.mechanisms.revision_gain_ev_total_equity {
                acc.rev_gain_sum += rev_ev;
                acc.rev_gain_count += 1;
            }
            if let Some(chars) = row.mechanisms.total_reasoning_chars {
                acc.reasoning_sum = acc.reasoning_sum.saturating_add(u128::from(chars));
                acc.reasoning_count += 1;
            }
            if let Some(applicable) = row.mechanisms.applicable_commitments {
                acc.applicable_sum = acc.applicable_sum.saturating_add(u64::from(applicable));
                acc.honoured_sum = acc
                    .honoured_sum
                    .saturating_add(u64::from(row.mechanisms.honoured_commitments.unwrap_or(0)));
            }
        }
    }

    let evaluated_arms: Vec<EvalArm> = evaluated_arms_set.into_iter().collect();
    let seed_block_coverage = seed_block_manifest
        .as_ref()
        .map(|sb| build_seed_block_coverage(sb, &scanned.leaves, &evaluated_arms));
    let mut voided_games_by_arm = BTreeMap::new();
    let mut arm_rows = Vec::with_capacity(evaluated_arms.len());

    for &arm in &evaluated_arms {
        let root_v = scanned
            .root_voided_by_arm
            .get(arm.as_str())
            .copied()
            .unwrap_or(0);
        let distinct_v = voided_games_distinct_by_arm
            .get(&arm)
            .map_or(0, |s| s.len() as u64);
        let voided_games = root_v.max(distinct_v);
        voided_games_by_arm.insert(arm.as_str().to_owned(), voided_games);

        let valid = valid_leaves_by_arm
            .get(&arm)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let n_valid = valid.len();
        let seeds_arm: BTreeSet<u64> = valid.iter().map(|l| l.seed).collect();
        let states_arm: BTreeSet<&str> = valid.iter().map(|l| l.state_id.as_str()).collect();
        let n_no_reply = valid.iter().filter(|l| l.outcome.decision.no_reply).count();
        let n_reply_refusals = valid
            .iter()
            .filter(|l| {
                l.outcome.decision.parse_failure || l.outcome.decision.refusal_code.is_some()
            })
            .count();
        let n_bundle_rejections = valid
            .iter()
            .filter(|l| {
                l.outcome.decision.refused_bundle.is_some()
                    || l.outcome.decision.refused_bundle_legs > 0
            })
            .count();
        let n_schema_commit_recoveries: usize = valid
            .iter()
            .map(|l| {
                usize::try_from(l.outcome.decision.schema_commit_recoveries).unwrap_or(usize::MAX)
            })
            .sum();
        let mut n_no_reply_schema_invalid = 0_usize;
        let mut n_no_reply_wrong_round = 0_usize;
        let mut n_no_reply_transport_or_blank = 0_usize;
        let mut refusal_counts = RefusalCodeCounts::default();
        let mut n_market_actions_parse_refused = 0_u64;
        let mut wall_secs_all: Vec<f64> = Vec::new();
        let mut wall_secs_delivered: Vec<f64> = Vec::new();
        let mut wall_secs_no_reply: Vec<f64> = Vec::new();
        let mut attempts_sum = 0_u64;
        let mut prompt_tokens_sum = 0_u128;
        let mut completion_tokens_sum = 0_u128;
        let mut n_finish_reason_length = 0_u64;
        let mut trigger_accums: BTreeMap<String, TriggerCallAccum> = BTreeMap::new();
        for leaf in valid {
            let dec = &leaf.outcome.decision;
            let parsed_code = dec
                .refusal_code
                .as_deref()
                .and_then(ReplyRefusalCode::from_code_str);
            if let Some(code) = parsed_code {
                refusal_counts.record(code);
            }
            for _ in &dec.invalid_recipients {
                refusal_counts.record(ReplyRefusalCode::MessageRecipientInvalid);
            }
            let parse_refused = u64::from(dec.parse_refused_market_actions)
                .max(u64::try_from(dec.invalid_market_actions.len()).unwrap_or(u64::MAX));
            n_market_actions_parse_refused =
                n_market_actions_parse_refused.saturating_add(parse_refused);
            refusal_counts.market_actions_parse_refused = refusal_counts
                .market_actions_parse_refused
                .saturating_add(parse_refused);
            if dec.refused_bundle.is_some() || dec.refused_bundle_legs > 0 {
                refusal_counts.refused_bundles += 1;
            }
            if dec.no_reply {
                match parsed_code {
                    Some(ReplyRefusalCode::ReplySchemaInvalid) => {
                        n_no_reply_schema_invalid += 1;
                    }
                    Some(
                        ReplyRefusalCode::TalkReplyHasOrders
                        | ReplyRefusalCode::ActReplyHasMessages,
                    ) => {
                        n_no_reply_wrong_round += 1;
                    }
                    _ => {
                        if dec.parse_failure {
                            n_no_reply_schema_invalid += 1;
                        } else {
                            n_no_reply_transport_or_blank += 1;
                        }
                    }
                }
            }
            if let Some(w) = dec.wall_secs.filter(|w| w.is_finite()) {
                wall_secs_all.push(w);
                if dec.no_reply {
                    wall_secs_no_reply.push(w);
                } else {
                    wall_secs_delivered.push(w);
                }
            }
            attempts_sum = attempts_sum.saturating_add(u64::from(dec.attempts));
            prompt_tokens_sum = prompt_tokens_sum.saturating_add(u128::from(dec.prompt_tokens));
            completion_tokens_sum =
                completion_tokens_sum.saturating_add(u128::from(dec.completion_tokens));
            collect_leaf_relay_round_diagnostics(
                &leaf.branch_dir,
                dec,
                &mut trigger_accums,
                &mut n_finish_reason_length,
            );
        }
        let mean_wall_secs = mean_f64_slice(&wall_secs_all);
        let p95_wall_secs = if wall_secs_all.is_empty() {
            None
        } else {
            wall_secs_all.sort_by(f64::total_cmp);
            Some(sorted_quantile_type7(&wall_secs_all, 0.95))
        };
        let mean_wall_secs_delivered = mean_f64_slice(&wall_secs_delivered);
        let mean_wall_secs_no_reply = mean_f64_slice(&wall_secs_no_reply);
        let mean_attempts = (n_valid > 0).then(|| (attempts_sum as f64) / (n_valid as f64));
        let mean_prompt_tokens =
            (n_valid > 0).then(|| (prompt_tokens_sum as f64) / (n_valid as f64));
        let mean_completion_tokens =
            (n_valid > 0).then(|| (completion_tokens_sum as f64) / (n_valid as f64));
        let round_diagnostics_by_trigger: BTreeMap<String, TriggerCallDiagnostics> = trigger_accums
            .into_iter()
            .map(|(trigger, acc)| {
                (
                    trigger,
                    TriggerCallDiagnostics {
                        n_calls: acc.n_calls,
                        mean_wall_secs: (acc.wall_count > 0)
                            .then(|| acc.wall_sum / (acc.wall_count as f64)),
                        mean_prompt_tokens: (acc.prompt_count > 0)
                            .then(|| (acc.prompt_sum as f64) / (acc.prompt_count as f64)),
                        mean_completion_tokens: (acc.comp_count > 0)
                            .then(|| (acc.comp_sum as f64) / (acc.comp_count as f64)),
                    },
                )
            })
            .collect();
        let mean_tool_calls_used = if n_valid > 0 {
            let sum_calls: u64 = valid
                .iter()
                .map(|l| u64::from(l.outcome.decision.tool_calls_used))
                .sum();
            Some((sum_calls as f64) / (n_valid as f64))
        } else {
            None
        };
        let mean_pbrs_delta = if n_valid > 0 {
            let sum_pbrs: i128 = valid
                .iter()
                .map(|l| {
                    i128::from(l.outcome.receipt.pbrs_deltas[usize::from(l.outcome.focal_seat)])
                })
                .sum();
            Some((sum_pbrs as f64) / (n_valid as f64))
        } else {
            None
        };

        let collect_arm = |map: &BTreeMap<(String, u64, EvalArm), Vec<f64>>| -> Vec<f64> {
            map.iter()
                .filter(|((_, _, a), _)| *a == arm)
                .flat_map(|(_, vs)| vs.iter().copied())
                .collect()
        };
        let ev_vals = collect_arm(&ev_by_state);
        let norm_vals = collect_arm(&norm_by_state);
        let regret_vals = collect_arm(&regret_by_state);
        let pct_vals = collect_arm(&pct_by_state);

        let j_acc = joined_accum_by_arm.get(&arm);
        let n_prescreened_excluded = j_acc.map_or(0, |a| a.prescreened_excluded);
        let mean_revision_gain_ev = j_acc.and_then(|a| {
            (a.rev_gain_count > 0).then(|| a.rev_gain_sum / (a.rev_gain_count as f64))
        });
        let mean_reasoning_chars = j_acc.and_then(|a| {
            (a.reasoning_count > 0).then(|| (a.reasoning_sum as f64) / (a.reasoning_count as f64))
        });
        let honour_rate = j_acc.and_then(|a| {
            (a.applicable_sum > 0).then(|| (a.honoured_sum as f64) / (a.applicable_sum as f64))
        });

        arm_rows.push(ReportArmSummary {
            arm,
            n_total_outcomes: total_count_by_arm.get(&arm).copied().unwrap_or(0),
            n_valid_outcomes: n_valid,
            n_voided_outcomes: voided_count_by_arm.get(&arm).copied().unwrap_or(0),
            voided_games,
            n_seeds: seeds_arm.len(),
            n_states: states_arm.len(),
            n_no_reply,
            n_reply_refusals,
            n_bundle_rejections,
            mean_tool_calls_used,
            mean_pbrs_delta,
            mean_ev_total_equity: mean_f64_slice(&ev_vals),
            mean_score_norm: mean_f64_slice(&norm_vals),
            n_prescreened_excluded,
            mean_regret_equity: mean_f64_slice(&regret_vals),
            mean_sensitivity_indep_percentile: mean_f64_slice(&pct_vals),
            mean_revision_gain_ev,
            mean_reasoning_chars,
            honour_rate,
            n_schema_commit_recoveries,
            n_no_reply_schema_invalid,
            n_no_reply_wrong_round,
            n_no_reply_transport_or_blank,
            refusal_counts,
            n_market_actions_parse_refused,
            mean_wall_secs,
            p95_wall_secs,
            mean_wall_secs_delivered,
            mean_wall_secs_no_reply,
            mean_attempts,
            mean_prompt_tokens,
            mean_completion_tokens,
            n_finish_reason_length,
            round_diagnostics_by_trigger,
        });
    }

    let summary_for_valid =
        crate::records::summarize_branch_outcomes(&valid_outcomes_for_wrong_part);
    let mut wrong_part_refusals = summary_for_valid.wrong_part_refusals;
    wrong_part_refusals.try_recompute_rates()?;

    let mut contrasts = Vec::new();
    for i in 0..evaluated_arms.len() {
        for j in (i + 1)..evaluated_arms.len() {
            let arm_a = evaluated_arms[i];
            let arm_b = evaluated_arms[j];
            for (metric, map) in [
                ("pbrs_delta", &pbrs_by_state),
                ("ev_total_equity", &ev_by_state),
                ("score_norm", &norm_by_state),
                ("regret_equity", &regret_by_state),
                ("sensitivity_indep_percentile", &pct_by_state),
            ] {
                if let Some(c) = aggregate_metric_contrast(
                    metric,
                    arm_a,
                    arm_b,
                    map,
                    &valid_state_seed,
                    opts.bootstrap_seed,
                    opts.bootstrap_samples,
                ) {
                    contrasts.push(c);
                }
            }
        }
    }

    let report = EvalBranchReport {
        schema_version: REPORT_SCHEMA_VERSION,
        communication,
        bootstrap_seed: opts.bootstrap_seed,
        bootstrap_samples: opts.bootstrap_samples,
        ci_level: DEFAULT_REPORT_CI_LEVEL,
        evaluated_arms,
        n_seeds: all_valid_seeds.len(),
        n_states: all_valid_states.len(),
        voided_games_by_arm,
        wrong_part_refusals,
        arms: arm_rows,
        contrasts,
        seed_block_coverage,
    };

    let json = format!("{}\n", to_sorted_pretty_json(&report)?);
    let text = render_report_text(&report);

    if let Some(ref dir) = opts.out_dir {
        fs::create_dir_all(dir)
            .map_err(|e| EvalError::Io(format!("create report out dir {}: {e}", dir.display())))?;
    }
    if let Some(ref p) = json_target {
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                EvalError::Io(format!("create report json dir {}: {e}", parent.display()))
            })?;
        }
        write_text_atomic(p, &json)?;
    }
    if let Some(ref p) = text_target {
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                EvalError::Io(format!("create report text dir {}: {e}", parent.display()))
            })?;
        }
        write_text_atomic(p, &text)?;
    }

    Ok(EvalReportResult { report, json, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed_block::{
        DEFAULT_SEED_BLOCK_RNG_SEED, SeedBlockEntrant, SeedBlockEntry, SeedBlockGameSpec,
    };

    #[test]
    fn render_report_text_aligns_large_milli_cred_columns_and_formats_ci_level() {
        let report = EvalBranchReport {
            schema_version: REPORT_SCHEMA_VERSION,
            communication: CommunicationMode::Talk,
            bootstrap_seed: DEFAULT_REPORT_BOOTSTRAP_SEED,
            bootstrap_samples: DEFAULT_REPORT_BOOTSTRAP_SAMPLES,
            ci_level: 0.90,
            evaluated_arms: vec![EvalArm::Off, EvalArm::On],
            n_seeds: 3,
            n_states: 6,
            voided_games_by_arm: BTreeMap::new(),
            wrong_part_refusals: WrongPartCounter::default(),
            arms: vec![
                ReportArmSummary {
                    arm: EvalArm::Off,
                    n_total_outcomes: 6,
                    n_valid_outcomes: 6,
                    n_voided_outcomes: 0,
                    voided_games: 0,
                    n_seeds: 3,
                    n_states: 6,
                    n_no_reply: 0,
                    n_reply_refusals: 0,
                    n_bundle_rejections: 0,
                    mean_tool_calls_used: Some(1.5),
                    mean_pbrs_delta: Some(-123_456.789),
                    mean_ev_total_equity: Some(987_654.321),
                    mean_score_norm: Some(0.5123),
                    n_prescreened_excluded: 0,
                    mean_regret_equity: None,
                    mean_sensitivity_indep_percentile: None,
                    mean_revision_gain_ev: None,
                    mean_reasoning_chars: None,
                    honour_rate: None,
                    n_schema_commit_recoveries: 0,
                    n_no_reply_schema_invalid: 0,
                    n_no_reply_wrong_round: 0,
                    n_no_reply_transport_or_blank: 0,
                    refusal_counts: RefusalCodeCounts::default(),
                    n_market_actions_parse_refused: 0,
                    mean_wall_secs: None,
                    p95_wall_secs: None,
                    mean_wall_secs_delivered: None,
                    mean_wall_secs_no_reply: None,
                    mean_attempts: None,
                    mean_prompt_tokens: None,
                    mean_completion_tokens: None,
                    n_finish_reason_length: 0,
                    round_diagnostics_by_trigger: BTreeMap::new(),
                },
                ReportArmSummary {
                    arm: EvalArm::On,
                    n_total_outcomes: 6,
                    n_valid_outcomes: 6,
                    n_voided_outcomes: 0,
                    voided_games: 0,
                    n_seeds: 3,
                    n_states: 6,
                    n_no_reply: 1,
                    n_reply_refusals: 0,
                    n_bundle_rejections: 0,
                    mean_tool_calls_used: Some(2.0),
                    mean_pbrs_delta: None,
                    mean_ev_total_equity: Some(-12.345),
                    mean_score_norm: None,
                    n_prescreened_excluded: 0,
                    mean_regret_equity: None,
                    mean_sensitivity_indep_percentile: None,
                    mean_revision_gain_ev: None,
                    mean_reasoning_chars: None,
                    honour_rate: None,
                    n_schema_commit_recoveries: 0,
                    n_no_reply_schema_invalid: 0,
                    n_no_reply_wrong_round: 0,
                    n_no_reply_transport_or_blank: 1,
                    refusal_counts: RefusalCodeCounts::default(),
                    n_market_actions_parse_refused: 0,
                    mean_wall_secs: None,
                    p95_wall_secs: None,
                    mean_wall_secs_delivered: None,
                    mean_wall_secs_no_reply: None,
                    mean_attempts: None,
                    mean_prompt_tokens: None,
                    mean_completion_tokens: None,
                    n_finish_reason_length: 0,
                    round_diagnostics_by_trigger: BTreeMap::new(),
                },
            ],
            contrasts: vec![
                ReportPairwiseContrast {
                    metric: "ev_total_equity".to_owned(),
                    arm_a: EvalArm::Off,
                    arm_b: EvalArm::On,
                    n_paired_seeds: 3,
                    n_paired_states: 6,
                    mean_seed_diff: Some(-123_456.789_0),
                    mean_state_diff: Some(-123_456.789_0),
                    se_seed_diff: Some(12_345.678_9),
                    sign_flip_p_two_sided: Some(0.03125),
                    sign_flip_method: "exact".to_owned(),
                    bootstrap_samples_requested: 1000,
                    bootstrap_valid_draws: 1000,
                    bootstrap_degenerate_draws: 0,
                    ci_level: 0.90,
                    studentized_ci_low: Some(-123_456.789_0),
                    studentized_ci_high: Some(123_456.789_0),
                    seed_diffs: Vec::new(),
                },
                ReportPairwiseContrast {
                    metric: "score_norm".to_owned(),
                    arm_a: EvalArm::Off,
                    arm_b: EvalArm::On,
                    n_paired_seeds: 3,
                    n_paired_states: 6,
                    mean_seed_diff: Some(0.1000),
                    mean_state_diff: Some(0.1000),
                    se_seed_diff: None,
                    sign_flip_p_two_sided: None,
                    sign_flip_method: "exact".to_owned(),
                    bootstrap_samples_requested: 1000,
                    bootstrap_valid_draws: 0,
                    bootstrap_degenerate_draws: 1000,
                    ci_level: 0.90,
                    studentized_ci_low: None,
                    studentized_ci_high: None,
                    seed_diffs: Vec::new(),
                },
            ],
            seed_block_coverage: None,
        };

        let rendered = render_report_text(&report);
        assert!(rendered.contains("units=milli-CRED"), "{rendered}");
        assert!(rendered.contains("90%_studentized_ci"), "{rendered}");
        assert!(!rendered.contains("95%_studentized_ci"), "{rendered}");
        assert!(
            rendered.contains("[-123456.7890, 123456.7890]"),
            "{rendered}"
        );

        let lines: Vec<&str> = rendered.lines().collect();
        let arms_idx = lines
            .iter()
            .position(|l| *l == "ARMS & VOIDED GAMES")
            .unwrap_or(usize::MAX);
        assert!(arms_idx.saturating_add(3) < lines.len(), "{rendered}");
        let arm_header_len = lines[arms_idx + 1].len();
        assert_eq!(lines[arms_idx + 2].len(), arm_header_len, "{rendered}");
        assert_eq!(lines[arms_idx + 3].len(), arm_header_len, "{rendered}");

        let contrasts_idx = lines
            .iter()
            .position(|l| *l == "PAIRWISE SEED-CLUSTER CONTRASTS (arm_b - arm_a)")
            .unwrap_or(usize::MAX);
        assert!(contrasts_idx.saturating_add(3) < lines.len(), "{rendered}");
        let contrast_header_len = lines[contrasts_idx + 1].len();
        assert_eq!(
            lines[contrasts_idx + 2].len(),
            contrast_header_len,
            "{rendered}"
        );
        assert_eq!(
            lines[contrasts_idx + 3].len(),
            contrast_header_len,
            "{rendered}"
        );
    }

    #[test]
    fn render_report_text_formats_joined_mechanisms_and_seed_block_coverage_tables() {
        let report = EvalBranchReport {
            schema_version: REPORT_SCHEMA_VERSION,
            communication: CommunicationMode::Talk,
            bootstrap_seed: DEFAULT_REPORT_BOOTSTRAP_SEED,
            bootstrap_samples: DEFAULT_REPORT_BOOTSTRAP_SAMPLES,
            ci_level: DEFAULT_REPORT_CI_LEVEL,
            evaluated_arms: vec![EvalArm::Off, EvalArm::On],
            n_seeds: 1,
            n_states: 4,
            voided_games_by_arm: BTreeMap::new(),
            wrong_part_refusals: WrongPartCounter::default(),
            arms: vec![
                ReportArmSummary {
                    arm: EvalArm::Off,
                    n_total_outcomes: 4,
                    n_valid_outcomes: 4,
                    n_voided_outcomes: 0,
                    voided_games: 0,
                    n_seeds: 1,
                    n_states: 4,
                    n_no_reply: 0,
                    n_reply_refusals: 0,
                    n_bundle_rejections: 0,
                    mean_tool_calls_used: Some(1.0),
                    mean_pbrs_delta: Some(12.5),
                    mean_ev_total_equity: Some(4500.0),
                    mean_score_norm: Some(0.65),
                    n_prescreened_excluded: 2,
                    mean_regret_equity: Some(1234.567),
                    mean_sensitivity_indep_percentile: Some(42.5),
                    mean_revision_gain_ev: Some(-18.25),
                    mean_reasoning_chars: Some(9876.5),
                    honour_rate: Some(0.75),
                    n_schema_commit_recoveries: 0,
                    n_no_reply_schema_invalid: 0,
                    n_no_reply_wrong_round: 0,
                    n_no_reply_transport_or_blank: 0,
                    refusal_counts: RefusalCodeCounts::default(),
                    n_market_actions_parse_refused: 0,
                    mean_wall_secs: None,
                    p95_wall_secs: None,
                    mean_wall_secs_delivered: None,
                    mean_wall_secs_no_reply: None,
                    mean_attempts: None,
                    mean_prompt_tokens: None,
                    mean_completion_tokens: None,
                    n_finish_reason_length: 0,
                    round_diagnostics_by_trigger: BTreeMap::new(),
                },
                ReportArmSummary {
                    arm: EvalArm::On,
                    n_total_outcomes: 4,
                    n_valid_outcomes: 4,
                    n_voided_outcomes: 0,
                    voided_games: 0,
                    n_seeds: 1,
                    n_states: 4,
                    n_no_reply: 0,
                    n_reply_refusals: 0,
                    n_bundle_rejections: 0,
                    mean_tool_calls_used: Some(2.0),
                    mean_pbrs_delta: Some(15.0),
                    mean_ev_total_equity: None,
                    mean_score_norm: None,
                    n_prescreened_excluded: 0,
                    mean_regret_equity: None,
                    mean_sensitivity_indep_percentile: None,
                    mean_revision_gain_ev: None,
                    mean_reasoning_chars: None,
                    honour_rate: None,
                    n_schema_commit_recoveries: 0,
                    n_no_reply_schema_invalid: 0,
                    n_no_reply_wrong_round: 0,
                    n_no_reply_transport_or_blank: 0,
                    refusal_counts: RefusalCodeCounts::default(),
                    n_market_actions_parse_refused: 0,
                    mean_wall_secs: None,
                    p95_wall_secs: None,
                    mean_wall_secs_delivered: None,
                    mean_wall_secs_no_reply: None,
                    mean_attempts: None,
                    mean_prompt_tokens: None,
                    mean_completion_tokens: None,
                    n_finish_reason_length: 0,
                    round_diagnostics_by_trigger: BTreeMap::new(),
                },
            ],
            contrasts: Vec::new(),
            seed_block_coverage: Some(SeedBlockCoverageSummary {
                expected_blocks: 1,
                expected_rotations: 4,
                observed_rotations: 3,
                complete_rotations: 2,
                incomplete_rotations: 1,
                voided_rotations: 0,
                missing_rotations: 1,
                unmatched_leaf_outcomes: 1,
                rotations: vec![
                    SeedBlockRotationCoverage {
                        seed: 301,
                        table_id: 800,
                        rotation_index: 0,
                        expected_game_dir: "seeds/seed-301/rot-0".to_owned(),
                        observed_valid_arms: vec![EvalArm::Off, EvalArm::On],
                        observed_voided_arms: Vec::new(),
                        missing_arms: Vec::new(),
                        matched_game_ids: vec!["g0".to_owned()],
                        status: "complete".to_owned(),
                    },
                    SeedBlockRotationCoverage {
                        seed: 301,
                        table_id: 800,
                        rotation_index: 1,
                        expected_game_dir: "seeds/seed-301/rot-1".to_owned(),
                        observed_valid_arms: vec![EvalArm::Off],
                        observed_voided_arms: Vec::new(),
                        missing_arms: vec![EvalArm::On],
                        matched_game_ids: vec!["g1".to_owned()],
                        status: "incomplete".to_owned(),
                    },
                ],
            }),
        };

        let rendered = render_report_text(&report);
        assert!(rendered.contains("1234.567"), "{rendered}");
        assert!(rendered.contains("42.50"), "{rendered}");
        assert!(rendered.contains("-18.250"), "{rendered}");
        assert!(rendered.contains("9876.5"), "{rendered}");
        assert!(rendered.contains("0.7500"), "{rendered}");

        let lines: Vec<&str> = rendered.lines().collect();
        let joined_idx = lines
            .iter()
            .position(|l| *l == "JOINED SCORING & MECHANISMS")
            .unwrap_or(usize::MAX);
        assert!(joined_idx.saturating_add(3) < lines.len(), "{rendered}");
        let joined_header_len = lines[joined_idx + 1].len();
        assert_eq!(lines[joined_idx + 2].len(), joined_header_len, "{rendered}");
        assert_eq!(lines[joined_idx + 3].len(), joined_header_len, "{rendered}");

        let cov_idx = lines
            .iter()
            .position(|l| {
                l.starts_with("SEED-BLOCK COVERAGE (blocks=1, expected=4, complete=2, incomplete=1, voided=0, missing=1, unmatched=1)")
            })
            .unwrap_or(usize::MAX);
        assert!(cov_idx.saturating_add(3) < lines.len(), "{rendered}");
        let cov_header_len = lines[cov_idx + 1].len();
        assert_eq!(lines[cov_idx + 2].len(), cov_header_len, "{rendered}");
        assert_eq!(lines[cov_idx + 3].len(), cov_header_len, "{rendered}");

        let legend_idx = lines
            .iter()
            .position(|l| *l == "COLUMN NOTES (LEGEND)")
            .unwrap_or(usize::MAX);
        assert!(legend_idx < lines.len(), "{rendered}");
        assert!(
            lines[legend_idx..].iter().any(|l| l.contains("JOINED:")),
            "{rendered}"
        );
        for line in &lines[legend_idx..] {
            assert!(
                line.chars().count() <= 100,
                "COLUMN NOTES line exceeds 100 chars ({}): {line}",
                line.chars().count()
            );
        }
    }

    #[test]
    fn build_seed_block_coverage_disambiguates_duplicate_models_and_classifies_statuses() {
        let guilds = ["Foundry", "Quarry", "Harbor", "Mint"];
        let entrants: Vec<SeedBlockEntrant> = guilds
            .iter()
            .enumerate()
            .map(|(i, g)| SeedBlockEntrant {
                entrant_index: i as u8,
                label_guild: (*g).to_owned(),
                backend: "file".to_owned(),
                model: "ClubBot".to_owned(),
            })
            .collect();
        let square = [[0, 1, 2, 3], [1, 2, 3, 0], [2, 3, 0, 1], [3, 0, 1, 2]];
        let games: Vec<SeedBlockGameSpec> = square
            .iter()
            .enumerate()
            .map(|(r, row)| SeedBlockGameSpec {
                rotation_index: r as u8,
                game_dir: format!("seeds/seed-10/rot-{r}"),
                seats_file: format!("seeds/seed-10/rot-{r}.seats.json"),
                seats_sha256: "0".repeat(64),
                seat_entrants: *row,
                seat_entrant_guilds: [
                    guilds[usize::from(row[0])].to_owned(),
                    guilds[usize::from(row[1])].to_owned(),
                    guilds[usize::from(row[2])].to_owned(),
                    guilds[usize::from(row[3])].to_owned(),
                ],
            })
            .collect();

        let manifest = SeedBlockManifest {
            schema_version: SEED_BLOCK_SCHEMA_VERSION,
            block_seed: DEFAULT_SEED_BLOCK_RNG_SEED,
            communication: CommunicationMode::Talk,
            arm: EvalArm::Off,
            turns: 1,
            source_seats_sha256: "0".repeat(64),
            table_guilds: [
                "Foundry".to_owned(),
                "Quarry".to_owned(),
                "Harbor".to_owned(),
                "Mint".to_owned(),
            ],
            entrants,
            blocks: vec![
                SeedBlockEntry {
                    seed: 10,
                    table_id: 50,
                    turn0_dir: "seeds/seed-10/turn0".to_owned(),
                    latin_square: square,
                    games: games.clone(),
                },
                SeedBlockEntry {
                    seed: 11,
                    table_id: 51,
                    turn0_dir: "seeds/seed-11/turn0".to_owned(),
                    latin_square: square,
                    games,
                },
            ],
        };

        let same_sig = vec![
            ("file".to_owned(), "ClubBot".to_owned()),
            ("file".to_owned(), "ClubBot".to_owned()),
            ("file".to_owned(), "ClubBot".to_owned()),
            ("file".to_owned(), "ClubBot".to_owned()),
        ];
        // Note: `game_a` has no `rot-<r>` in its path and sorts before `game_z` (in `rot-0`),
        // testing 2-pass matching: Pass 1 binds `game_z` -> rot-0 & `game_pv` -> rot-2,
        // `game_v` -> rot-3, while Pass 2 assigns `game_a` cleanly to remaining free slot rot-1!
        let p_rot0_off = PathBuf::from("branches/rot-0/off");
        let p_rot0_on = PathBuf::from("branches/rot-0/on");
        let p_custom_off = PathBuf::from("branches/custom_dir/off");
        let p_rot2_off = PathBuf::from("branches/rot-2/off");
        let p_rot2_on = PathBuf::from("branches/rot-2/on");
        let p_rot3_on = PathBuf::from("branches/rot-3/on");
        let p_unknown = PathBuf::from("branches/unknown/off");

        let views = vec![
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_a",
                branch_dir: &p_custom_off,
                arm: EvalArm::Off,
                seat_signature: &same_sig,
                is_voided: false,
            },
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_z",
                branch_dir: &p_rot0_off,
                arm: EvalArm::Off,
                seat_signature: &same_sig,
                is_voided: false,
            },
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_z",
                branch_dir: &p_rot0_on,
                arm: EvalArm::On,
                seat_signature: &same_sig,
                is_voided: false,
            },
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_pv",
                branch_dir: &p_rot2_off,
                arm: EvalArm::Off,
                seat_signature: &same_sig,
                is_voided: false,
            },
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_pv",
                branch_dir: &p_rot2_on,
                arm: EvalArm::On,
                seat_signature: &same_sig,
                is_voided: true,
            },
            CoverageLeafView {
                seed: 10,
                table_id: 50,
                source_game_id: "game_v",
                branch_dir: &p_rot3_on,
                arm: EvalArm::On,
                seat_signature: &same_sig,
                is_voided: true,
            },
            CoverageLeafView {
                seed: 999,
                table_id: 50,
                source_game_id: "game_unknown",
                branch_dir: &p_unknown,
                arm: EvalArm::Off,
                seat_signature: &same_sig,
                is_voided: false,
            },
        ];

        let summary =
            build_seed_block_coverage_from_views(&manifest, &views, &[EvalArm::Off, EvalArm::On]);
        assert_eq!(summary.expected_blocks, 2);
        assert_eq!(summary.expected_rotations, 8);
        assert_eq!(summary.observed_rotations, 4);
        assert_eq!(summary.complete_rotations, 1);
        assert_eq!(summary.incomplete_rotations, 1);
        assert_eq!(summary.voided_rotations, 2);
        assert_eq!(summary.missing_rotations, 4);
        assert_eq!(summary.unmatched_leaf_outcomes, 1);

        assert_eq!(summary.rotations[0].status, "complete");
        assert_eq!(summary.rotations[0].matched_game_ids, vec!["game_z"]);
        assert_eq!(summary.rotations[1].status, "incomplete");
        assert_eq!(summary.rotations[1].matched_game_ids, vec!["game_a"]);
        assert_eq!(summary.rotations[1].missing_arms, vec![EvalArm::On]);
        assert_eq!(summary.rotations[2].status, "partially_voided");
        assert_eq!(summary.rotations[2].observed_valid_arms, vec![EvalArm::Off]);
        assert_eq!(summary.rotations[2].observed_voided_arms, vec![EvalArm::On]);
        assert_eq!(summary.rotations[3].status, "voided");
        assert_eq!(summary.rotations[3].observed_voided_arms, vec![EvalArm::On]);
        assert_eq!(summary.rotations[4].status, "missing");
        assert_eq!(summary.rotations[4].seed, 11);
    }

    #[test]
    fn run_report_breaks_down_refusals_no_reply_subreasons_and_schema_commit() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "ml_eval_report_telemetry_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let mut host = match league_core::EvalHost::from_standard_setup_with_model_seats(
            league_core::TableId(991),
            4,
            7,
            10,
            &[false, true, true, true],
        ) {
            Ok(h) => h,
            Err(e) => panic!("host: {e}"),
        };
        if let Err(e) = host.apply_act_submissions(&BTreeMap::new()) {
            panic!("apply empty: {e}");
        }
        let receipt = match host.sweep_turn() {
            Ok(r) => r,
            Err(e) => panic!("sweep: {e}"),
        };

        let make_leaf = |sub: &str,
                         gid: &str,
                         arm: EvalArm,
                         round: league_relay::Round,
                         no_reply: bool,
                         parse_failure: bool,
                         refusal_code: Option<&str>,
                         invalid_recipients: Vec<String>,
                         refused_bundle_legs: u32,
                         schema_commit_recoveries: u32| {
            let dir = root.join(sub);
            assert!(fs::create_dir_all(&dir).is_ok());
            let dec = crate::records::EvalDecisionRecord {
                game_id: gid.to_owned(),
                table_id: 991,
                day: 1,
                round,
                seat: 0,
                guild: "Foundry".to_owned(),
                arm,
                communication: CommunicationMode::Talk,
                seat_kind: "Model".to_owned(),
                keeps_notes: false,
                notes_present: false,
                raw_reply: None,
                discarded_reply_path: None,
                discarded_reply_sha256: None,
                attempts: 1,
                failed_attempts: Vec::new(),
                prompt_tokens: 10,
                completion_tokens: 5,
                wall_secs: Some(0.05),
                tool_calls_used: 0,
                schema_commit_recoveries,
                parse_failure,
                refused_market_actions: 0,
                parse_refused_market_actions: 0,
                invalid_market_actions: Vec::new(),
                refused_bundle_legs,
                cleared_non_empty_actions: false,
                intermediate_bundle_sha256s: Vec::new(),
                prompt_token_ids_sha256s: Vec::new(),
                prompt_token_ids_source: None,
                prompt_token_ids_template_check: None,
                reply_token_ids: Vec::new(),
                reply_top_logprobs: Vec::new(),
                loaded_history_sha256: BTreeMap::new(),
                refusal_code: refusal_code.map(str::to_owned),
                refusal_reason: None,
                invalid_recipients,
                no_reply,
                apply_report: None,
                refused_bundle: None,
                club_bot_baseline: None,
            };
            let outcome = BranchArmOutcome {
                source_game_id: gid.to_owned(),
                table_id: 991,
                day: 1,
                focal_seat: 0,
                focal_guild: "Foundry".to_owned(),
                arm,
                communication: CommunicationMode::Talk,
                decision: dec,
                receipt: receipt.clone(),
            };
            let manifest = EvalManifest {
                game_id: gid.to_owned(),
                table_id: 991,
                seed: 7,
                arm,
                communication: CommunicationMode::Talk,
                eval_reply_wording_arm: "v2_eval_reply_2026_11_21_r1".to_owned(),
                relay_wording_arm: arm.as_str().to_owned(),
                wrapper_version: "v2_seat_brief_2026_11_21_r3".to_owned(),
                wrapper_sha256: "b".repeat(64),
                pass_b_limit: "0".to_owned(),
                played_turns: 1,
                crate_git_sha: "a".repeat(40),
                wording_digests: None,
                serving: None,
                serving_env_snapshot: BTreeMap::new(),
                seats: Vec::new(),
                seat_regents: BTreeMap::new(),
                turn_regent_audit: Vec::new(),
                voided: false,
                void_error_code: None,
                voided_games_by_arm: BTreeMap::new(),
                refusal_counts_by_seat: BTreeMap::new(),
                refusal_counts_by_arm: BTreeMap::new(),
                wrong_part_refusals: WrongPartCounter::default(),
            };
            match (
                serde_json::to_string_pretty(&outcome),
                serde_json::to_string_pretty(&manifest),
            ) {
                (Ok(o), Ok(m)) => {
                    assert!(fs::write(dir.join("outcome.json"), o).is_ok());
                    assert!(fs::write(dir.join("manifest.json"), m).is_ok());
                }
                _ => panic!("serialize report test fixture"),
            }
        };

        make_leaf(
            "g0/on",
            "g0",
            EvalArm::On,
            league_relay::Round::Act,
            false,
            false,
            None,
            Vec::new(),
            0,
            1,
        );
        make_leaf(
            "g1/on",
            "g1",
            EvalArm::On,
            league_relay::Round::Act,
            true,
            true,
            Some("REPLY_SCHEMA_INVALID"),
            Vec::new(),
            0,
            0,
        );
        make_leaf(
            "g2/on",
            "g2",
            EvalArm::On,
            league_relay::Round::Act,
            true,
            false,
            Some("ACT_REPLY_HAS_MESSAGES"),
            Vec::new(),
            0,
            0,
        );
        make_leaf(
            "g3/on",
            "g3",
            EvalArm::On,
            league_relay::Round::Act,
            true,
            false,
            None,
            Vec::new(),
            0,
            0,
        );
        make_leaf(
            "g4/on",
            "g4",
            EvalArm::On,
            league_relay::Round::Act,
            false,
            true,
            Some("ACT_REPLY_INVALID"),
            Vec::new(),
            2,
            0,
        );
        make_leaf(
            "g5/on",
            "g5",
            EvalArm::On,
            league_relay::Round::Talk,
            false,
            true,
            Some("TALK_REPLY_INVALID"),
            vec!["MESSAGE_RECIPIENT_INVALID: Quarry[0]: unknown".to_owned()],
            0,
            0,
        );

        let res = match run_report(&ReportOptions {
            branch_dirs: vec![root.clone()],
            bootstrap_samples: 50,
            ..ReportOptions::default()
        }) {
            Ok(r) => r,
            Err(e) => panic!("run_report: {e}"),
        };
        assert_eq!(res.report.arms.len(), 1);
        let on = &res.report.arms[0];
        assert_eq!(on.n_valid_outcomes, 6);
        assert_eq!(on.n_no_reply, 3);
        assert_eq!(on.n_no_reply_schema_invalid, 1);
        assert_eq!(on.n_no_reply_wrong_round, 1);
        assert_eq!(on.n_no_reply_transport_or_blank, 1);
        assert_eq!(on.n_reply_refusals, 4);
        assert_eq!(on.n_bundle_rejections, 1);
        assert_eq!(on.n_schema_commit_recoveries, 1);
        assert_eq!(on.refusal_counts.reply_schema_invalid, 1);
        assert_eq!(on.refusal_counts.act_reply_has_messages, 1);
        assert_eq!(on.refusal_counts.act_reply_invalid, 1);
        assert_eq!(on.refusal_counts.talk_reply_invalid, 1);
        assert_eq!(on.refusal_counts.message_recipient_invalid, 1);
        assert_eq!(on.refusal_counts.refused_bundles, 1);

        let lines: Vec<&str> = res.text.lines().collect();
        let arms_idx = lines
            .iter()
            .position(|l| *l == "ARMS & VOIDED GAMES")
            .unwrap_or(usize::MAX);
        assert!(arms_idx.saturating_add(2) < lines.len(), "{}", res.text);
        assert!(lines[arms_idx + 1].contains("refusals"), "{}", res.text);
        assert!(lines[arms_idx + 1].contains("bundle_rej"), "{}", res.text);
        assert!(lines[arms_idx + 1].contains("schema_cmt"), "{}", res.text);
        assert_eq!(
            lines[arms_idx + 2].len(),
            lines[arms_idx + 1].len(),
            "{}",
            res.text
        );

        let bd_idx = lines
            .iter()
            .position(|l| *l == "REFUSALS & NO_REPLY BREAKDOWN")
            .unwrap_or(usize::MAX);
        assert!(bd_idx.saturating_add(2) < lines.len(), "{}", res.text);
        assert_eq!(
            lines[bd_idx + 2].len(),
            lines[bd_idx + 1].len(),
            "{}",
            res.text
        );
        assert!(res.text.contains("COLUMN NOTES (LEGEND)"), "{}", res.text);
        assert!(
            res.text.contains("schema_cmt=SCHEMA_COMMIT"),
            "{}",
            res.text
        );
        assert!(
            res.text.contains("nr_schema=no_reply subset"),
            "{}",
            res.text
        );
        assert!(
            res.text
                .contains("schema_inv=REPLY_SCHEMA_INVALID across all valid outcomes"),
            "{}",
            res.text
        );
        let legend_idx = lines
            .iter()
            .position(|l| *l == "COLUMN NOTES (LEGEND)")
            .unwrap_or(usize::MAX);
        assert!(legend_idx < lines.len(), "{}", res.text);
        for line in &lines[legend_idx..] {
            assert!(
                line.chars().count() <= 100,
                "COLUMN NOTES line exceeds 100 chars ({}): {line}",
                line.chars().count()
            );
        }

        // Legacy ReportArmSummary JSON lacking the new fields deserializes with defaults.
        let legacy_json = r#"{
            "arm": "off",
            "n_total_outcomes": 1,
            "n_valid_outcomes": 1,
            "n_voided_outcomes": 0,
            "voided_games": 0,
            "n_seeds": 1,
            "n_states": 1,
            "n_no_reply": 0,
            "n_reply_refusals": 0,
            "n_bundle_rejections": 0,
            "mean_tool_calls_used": 0.0,
            "mean_pbrs_delta": 0.0,
            "mean_ev_total_equity": null,
            "mean_score_norm": null
        }"#;
        let legacy_parsed: ReportArmSummary = match serde_json::from_str(legacy_json) {
            Ok(v) => v,
            Err(e) => panic!("legacy ReportArmSummary deserialize: {e}"),
        };
        assert_eq!(legacy_parsed.n_schema_commit_recoveries, 0);
        assert_eq!(legacy_parsed.n_no_reply_schema_invalid, 0);
        assert_eq!(legacy_parsed.refusal_counts, RefusalCodeCounts::default());
        assert_eq!(legacy_parsed.n_market_actions_parse_refused, 0);
        assert_eq!(legacy_parsed.mean_wall_secs, None);
        assert_eq!(legacy_parsed.p95_wall_secs, None);
        assert_eq!(legacy_parsed.mean_wall_secs_delivered, None);
        assert_eq!(legacy_parsed.mean_wall_secs_no_reply, None);
        assert_eq!(legacy_parsed.mean_attempts, None);
        assert_eq!(legacy_parsed.mean_prompt_tokens, None);
        assert_eq!(legacy_parsed.mean_completion_tokens, None);
        assert_eq!(legacy_parsed.n_finish_reason_length, 0);
        assert!(legacy_parsed.round_diagnostics_by_trigger.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_report_aggregates_per_trigger_latency_tokens_length_and_ma_parse_refused() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "ml_eval_report_latency_diag_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let mut host = match league_core::EvalHost::from_standard_setup_with_model_seats(
            league_core::TableId(992),
            4,
            11,
            12,
            &[false, true, true, true],
        ) {
            Ok(h) => h,
            Err(e) => panic!("host: {e}"),
        };
        if let Err(e) = host.apply_act_submissions(&BTreeMap::new()) {
            panic!("apply empty: {e}");
        }
        let receipt = match host.sweep_turn() {
            Ok(r) => r,
            Err(e) => panic!("sweep: {e}"),
        };

        let write_leaf = |sub: &str,
                          gid: &str,
                          no_reply: bool,
                          wall_secs: Option<f64>,
                          attempts: u32,
                          prompt_tokens: u64,
                          completion_tokens: u64,
                          parse_refused_ma: u32,
                          calls_lines: &[serde_json::Value],
                          http_replies: &[(&str, u16, bool, &str)]| {
            let dir = root.join(sub);
            assert!(fs::create_dir_all(dir.join("relay/seats")).is_ok());
            let mut invalid_ma = Vec::new();
            for i in 0..parse_refused_ma {
                invalid_ma.push(crate::reply::InvalidMarketActionDiagnostic {
                    action_index: i as usize,
                    action_kind: Some("bogus".to_owned()),
                    reason: "invalid market action".to_owned(),
                });
            }
            let dec = crate::records::EvalDecisionRecord {
                game_id: gid.to_owned(),
                table_id: 992,
                day: 1,
                round: league_relay::Round::Act,
                seat: 0,
                guild: "Foundry".to_owned(),
                arm: EvalArm::On,
                communication: CommunicationMode::Talk,
                seat_kind: "Model".to_owned(),
                keeps_notes: false,
                notes_present: false,
                raw_reply: None,
                discarded_reply_path: None,
                discarded_reply_sha256: None,
                attempts,
                failed_attempts: Vec::new(),
                prompt_tokens,
                completion_tokens,
                wall_secs,
                tool_calls_used: 1,
                schema_commit_recoveries: 0,
                parse_failure: false,
                refused_market_actions: 0,
                parse_refused_market_actions: parse_refused_ma,
                invalid_market_actions: invalid_ma,
                refused_bundle_legs: 0,
                cleared_non_empty_actions: false,
                intermediate_bundle_sha256s: Vec::new(),
                prompt_token_ids_sha256s: Vec::new(),
                prompt_token_ids_source: None,
                prompt_token_ids_template_check: None,
                reply_token_ids: Vec::new(),
                reply_top_logprobs: Vec::new(),
                loaded_history_sha256: BTreeMap::new(),
                refusal_code: None,
                refusal_reason: None,
                invalid_recipients: Vec::new(),
                no_reply,
                apply_report: None,
                refused_bundle: None,
                club_bot_baseline: None,
            };
            let outcome = BranchArmOutcome {
                source_game_id: gid.to_owned(),
                table_id: 992,
                day: 1,
                focal_seat: 0,
                focal_guild: "Foundry".to_owned(),
                arm: EvalArm::On,
                communication: CommunicationMode::Talk,
                decision: dec,
                receipt: receipt.clone(),
            };
            let manifest = EvalManifest {
                game_id: gid.to_owned(),
                table_id: 992,
                seed: 11,
                arm: EvalArm::On,
                communication: CommunicationMode::Talk,
                eval_reply_wording_arm: "v2_eval_reply_2026_11_21_r1".to_owned(),
                relay_wording_arm: "on".to_owned(),
                wrapper_version: "v2_seat_brief_2026_11_21_r3".to_owned(),
                wrapper_sha256: "b".repeat(64),
                pass_b_limit: "0".to_owned(),
                played_turns: 1,
                crate_git_sha: "a".repeat(40),
                wording_digests: None,
                serving: None,
                serving_env_snapshot: BTreeMap::new(),
                seats: Vec::new(),
                seat_regents: BTreeMap::new(),
                turn_regent_audit: Vec::new(),
                voided: false,
                void_error_code: None,
                voided_games_by_arm: BTreeMap::new(),
                refusal_counts_by_seat: BTreeMap::new(),
                refusal_counts_by_arm: BTreeMap::new(),
                wrong_part_refusals: WrongPartCounter::default(),
            };
            if let (Ok(o), Ok(m)) = (
                serde_json::to_string_pretty(&outcome),
                serde_json::to_string_pretty(&manifest),
            ) {
                assert!(fs::write(dir.join("outcome.json"), o).is_ok());
                assert!(fs::write(dir.join("manifest.json"), m).is_ok());
            } else {
                panic!("serialize fixture");
            }
            let calls_txt: String = calls_lines.iter().map(|v| format!("{v}\n")).collect();
            assert!(fs::write(dir.join("relay/calls.jsonl"), calls_txt).is_ok());
            for (idx, (resv_id, status, is_late, finish_reason)) in http_replies.iter().enumerate()
            {
                let rec = SavedHttpReplyRecord {
                    day: "01".to_owned(),
                    round: league_relay::Round::Act,
                    guild: "Foundry".to_owned(),
                    run_id: "run-1".to_owned(),
                    reservation_id: (*resv_id).to_owned(),
                    request_body_sha256: "req".to_owned(),
                    round_index: idx,
                    attempt: 1,
                    status: *status,
                    is_late: *is_late,
                    body_redacted: false,
                    redacted_secret_field_paths: Vec::new(),
                    body_sha256: "b".repeat(64),
                    body: serde_json::json!({
                        "choices": [{
                            "finish_reason": finish_reason,
                            "message": { "role": "assistant", "content": "{}" }
                        }]
                    })
                    .to_string(),
                    prompt_token_ids_sha256: None,
                    prompt_token_ids_count: None,
                    prompt_token_ids_source: None,
                    prompt_token_ids_template_check: None,
                };
                if let Ok(raw) = serde_json::to_string(&rec) {
                    assert!(
                        fs::write(
                            dir.join(format!(
                                "relay/seats/Foundry.day-01-act.http-reply-round-{idx}-attempt-1.json"
                            )),
                            raw
                        )
                        .is_ok()
                    );
                } else {
                    panic!("serialize SavedHttpReplyRecord");
                }
            }
        };

        let call_row = |trigger: &str,
                        outcome: &str,
                        wall: Option<f64>,
                        pt: Option<u64>,
                        ct: Option<u64>,
                        resv: &str| {
            serde_json::json!({
                "time_utc": "2026-12-06T00:00:00.000Z",
                "day": "01",
                "round": "act",
                "guild": "Foundry",
                "attempt": 1,
                "trigger": trigger,
                "model_requested": "m",
                "model_returned": "m",
                "request_body_sha256": "req",
                "reply_sha256": null,
                "prompt_tokens": pt,
                "completion_tokens": ct,
                "total_tokens": pt.zip(ct).map(|(a, b)| a + b),
                "wall_secs": wall,
                "cost": 0.0,
                "latency_ms": 100,
                "outcome": outcome,
                "error": null,
                "reservation_id": resv
            })
        };

        write_leaf(
            "g0/on",
            "g0",
            false,
            Some(1.0),
            2,
            300,
            100,
            2,
            &[
                call_row("turn", "RESERVED", None, None, None, "r0"),
                call_row("turn", "TOOL_CALL", Some(0.4), Some(100), Some(40), "r0"),
                call_row("tool_followup", "OK", Some(0.6), Some(200), Some(60), "r1"),
            ],
            &[("r0", 200, false, "tool_calls"), ("r1", 200, false, "stop")],
        );
        write_leaf(
            "g1/on",
            "g1",
            true,
            Some(3.0),
            3,
            900,
            500,
            0,
            &[
                call_row("turn", "TOOL_CALL", Some(1.0), Some(300), Some(200), "r2"),
                call_row(
                    "schema_commit",
                    "NO_REPLY",
                    Some(2.0),
                    Some(600),
                    Some(300),
                    "r3",
                ),
            ],
            &[
                ("r2", 200, false, "tool_calls"),
                ("r3", 200, false, "length"),
                // Late / non-200 length entries must NOT be counted:
                ("r3", 200, true, "length"),
                ("r3", 500, false, "length"),
            ],
        );

        let res = match run_report(&ReportOptions {
            branch_dirs: vec![root.clone()],
            bootstrap_samples: 50,
            ..ReportOptions::default()
        }) {
            Ok(r) => r,
            Err(e) => panic!("run_report: {e}"),
        };
        assert_eq!(res.report.arms.len(), 1);
        let on = &res.report.arms[0];
        assert_eq!(on.n_market_actions_parse_refused, 2);
        assert_eq!(on.refusal_counts.market_actions_parse_refused, 2);
        assert_eq!(on.mean_wall_secs, Some(2.0));
        assert!(
            on.p95_wall_secs.is_some_and(|v| (v - 2.9).abs() < 1e-12),
            "unexpected p95_wall_secs: {:?}",
            on.p95_wall_secs
        );
        assert_eq!(on.mean_wall_secs_delivered, Some(1.0));
        assert_eq!(on.mean_wall_secs_no_reply, Some(3.0));
        assert_eq!(on.mean_attempts, Some(2.5));
        assert_eq!(on.mean_prompt_tokens, Some(600.0));
        assert_eq!(on.mean_completion_tokens, Some(300.0));
        assert_eq!(on.n_finish_reason_length, 1);

        let turn_trig = on
            .round_diagnostics_by_trigger
            .get("turn")
            .unwrap_or_else(|| panic!("missing turn trigger"));
        assert_eq!(turn_trig.n_calls, 2);
        assert!(
            turn_trig
                .mean_wall_secs
                .is_some_and(|v| (v - 0.7).abs() < 1e-12),
            "unexpected turn mean_wall_secs: {:?}",
            turn_trig.mean_wall_secs
        );
        assert_eq!(turn_trig.mean_prompt_tokens, Some(200.0));
        assert_eq!(turn_trig.mean_completion_tokens, Some(120.0));

        let tf_trig = on
            .round_diagnostics_by_trigger
            .get("tool_followup")
            .unwrap_or_else(|| panic!("missing tool_followup trigger"));
        assert_eq!(tf_trig.n_calls, 1);
        assert!(
            tf_trig
                .mean_wall_secs
                .is_some_and(|v| (v - 0.6).abs() < 1e-12),
            "unexpected tool_followup mean_wall_secs: {:?}",
            tf_trig.mean_wall_secs
        );

        let sc_trig = on
            .round_diagnostics_by_trigger
            .get("schema_commit")
            .unwrap_or_else(|| panic!("missing schema_commit trigger"));
        assert_eq!(sc_trig.n_calls, 1);
        assert_eq!(sc_trig.mean_wall_secs, Some(2.0));
        assert_eq!(sc_trig.mean_prompt_tokens, Some(600.0));
        assert_eq!(sc_trig.mean_completion_tokens, Some(300.0));

        assert!(
            res.text.contains("LATENCY & TOKEN DIAGNOSTICS"),
            "{}",
            res.text
        );
        assert!(
            res.text.contains("PER-TRIGGER CALL BREAKDOWN"),
            "{}",
            res.text
        );
        assert!(res.text.contains("ma_inv"), "{}", res.text);
        let lines: Vec<&str> = res.text.lines().collect();
        let legend_idx = lines
            .iter()
            .position(|l| *l == "COLUMN NOTES (LEGEND)")
            .unwrap_or(usize::MAX);
        assert!(legend_idx < lines.len(), "{}", res.text);
        for line in &lines[legend_idx..] {
            assert!(
                line.chars().count() <= 100,
                "COLUMN NOTES line exceeds 100 chars ({}): {line}",
                line.chars().count()
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
