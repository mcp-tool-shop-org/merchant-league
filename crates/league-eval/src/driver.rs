//! Core Evaluation Mode driver (`play`, `branch`, and shared atomic write / seat-validation helpers) for `league-eval`.
//!
//! Coordinates [`league_core::EvalHost`], [`league_core::ClubBot`], and `league-relay` without ever
//! invoking non-eval host APIs (`ClubHost`), `write_save_and_seal`, or `engine-internals`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use league_core::{
    ClubBot, EvalActSubmission, EvalHost, EvalSeatApplyReport, HARD_TURN_CAP, PublicSweepReceipt,
    ReplayOutcome, Seat, TableId, TurnPhase, replay_eval_season,
};
use league_relay::{
    ApiKey, CallLogEntry, LocalReasoningBudgetKey, LocalSeat, MAX_REDACTION_SCAN_BYTES, MemoryMode,
    PreviewToolMode, RawHttpResponse, ReasoningEffort, Round, SavedDiscardedReplyRecord,
    SavedHttpReplyRecord, SavedToolRoundRecord, SchemaProfile, SeatBackend, SeatFile, SeatOutcome,
    SeatSpec, ToolCallIdFormat, TranscriptEntry, Transport, TransportError, TurnConfig,
    TurnSummary, UntrustedWhisper, build_discriminated_control_turn_orders_tool_definition,
    build_discriminated_preview_turn_orders_tool_definition,
    build_discriminated_silent_control_turn_orders_tool_definition,
    build_discriminated_silent_preview_turn_orders_tool_definition,
    canonical_tool_definition_sha256, parse_preview_tool_arguments,
    parse_silent_preview_tool_arguments, redact_secrets_multi_with_limit, run_turn, sha256_hex,
};
use serde::Serialize;

use crate::EvalError;
use crate::baselines::{
    EvalFileSeatModel, decide_scripted_baseline_act, decide_scripted_baseline_talk,
};
use crate::records::{
    BranchArmOutcome, BranchManifest, BranchSummary, CommunicationMode, DecisionTokenTopLogprobs,
    DecisionTopLogprobEntry, EvalArm, EvalDecisionRecord, EvalManifest, EvalManifestSeat,
    EvalSetupFile, FailedRelayAttempt, PASS_B_LIMIT_STATEMENT, RefusalCodeCounts,
    RefusedBundleRecord, TurnRegentAuditRecord, WrongPartCounter, count_bundle_legs,
    summarize_branch_outcomes,
};
use crate::reply::{
    ReplyRefusalCode, classify_wrong_round_from_raw_text, parse_eval_act_reply_for_communication,
    parse_eval_talk_reply,
};
use crate::schema::{build_eval_response_format_config, build_eval_silent_response_format_config};
use crate::select::{SelectionList, expand_home_path};
use crate::serving::{
    CrateGitShaSource, EngineKind, ServingManifestRecord, WordingArmDigests,
    capture_serving_env_snapshot, load_and_validate_serving_manifest, resolve_crate_git_sha_from,
};
use crate::view::{
    build_act_negotiation_inputs, render_preview_state_json,
    render_seat_view_markdown_for_communication,
};
use crate::wording::{
    EVAL_REPLY_WORDING_ARM, EVAL_SILENT_REPLY_WORDING_ARM, resolve_pinned_wrapper_for_communication,
};

/// Inert mock transport for all-`ClubBot` offline runs with zero HTTP calls.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTransport;

impl Transport for NoopTransport {
    fn post_chat_completions(
        &self,
        _url: &str,
        _body: &str,
        _timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        Err(TransportError::Network(
            "NoopTransport invoked unexpectedly with an automated seat".to_owned(),
        ))
    }
}

/// Arguments for [`run_play_with_transport`].
#[derive(Debug, Clone)]
pub struct PlayOptions {
    /// Target game directory (`eval-<table>.{save.json,seal}`, `setup.json`, `manifest.json`, `checkpoints/`).
    pub game_dir: PathBuf,
    /// Path to 4-seat `seats.json`.
    pub seats_path: PathBuf,
    /// Path to pinned seat wrapper markdown brief.
    pub wrapper_path: PathBuf,
    /// Optional explicit `--wrapper-version` string (must match the pinned version when set).
    pub wrapper_version: Option<String>,
    /// Optional path to `--serving-manifest <path>` (required whenever any seat uses a `Model` backend).
    pub serving_manifest_path: Option<PathBuf>,
    /// Evaluation arm (`off`, `control`, or `on`).
    pub arm: EvalArm,
    /// Table identifier (`TableId`).
    pub table_id: u64,
    /// Table layout seed passed to `EvalHost`.
    pub seed: u64,
    /// Maximum turns to play in this run (`1..=32`).
    pub turns: u8,
    /// Prompt memory mode (`snapshot`, `emc`, or `full`).
    pub memory_mode: MemoryMode,
    /// Live transport gate flag.
    pub live: bool,
    /// OpenRouter cumulative credit spend ceiling.
    pub cap_credits: Option<f64>,
    /// Local VM cumulative GPU-seconds spend ceiling.
    pub cap_gpu_secs: Option<f64>,
    /// Explicitly permitted VM-local hosts beyond loopback.
    pub allowed_vm_hosts: Vec<String>,
}

/// Arguments for [`run_branch_with_transport`].
#[derive(Debug, Clone)]
pub struct BranchOptions {
    /// Pre-act checkpoint prefix (`<game_dir>/checkpoints/day-DD-pre-act`); mutually exclusive with `list_path`.
    pub checkpoint_prefix: Option<PathBuf>,
    /// Path to selection JSON written by `league-eval select --out`; mutually exclusive with `checkpoint_prefix`.
    pub list_path: Option<PathBuf>,
    /// Focal seat guild or `0..3` seat index (required with `checkpoint_prefix`).
    pub focal_seat: Option<String>,
    /// Path to 4-seat `seats.json` providing the focal seat's backend/sampling config.
    pub seats_path: PathBuf,
    /// Path to pinned seat wrapper markdown brief.
    pub wrapper_path: PathBuf,
    /// Optional path to `--serving-manifest <path>` (required when branching a `Model` seat).
    pub serving_manifest_path: Option<PathBuf>,
    /// Arms to evaluate from the frozen pre-act state (e.g. `[Off, Control, On]`).
    pub arms: Vec<EvalArm>,
    /// Root output directory where only spectator/public branch artifacts are written.
    pub out_dir: PathBuf,
    /// Prompt memory mode (`snapshot`, `emc`, or `full`).
    pub memory_mode: MemoryMode,
    /// Live transport gate flag.
    pub live: bool,
    /// OpenRouter credit ceiling per branch invocation.
    pub cap_credits: Option<f64>,
    /// Local VM GPU-seconds ceiling per branch invocation.
    pub cap_gpu_secs: Option<f64>,
    /// Explicitly permitted VM-local hosts beyond loopback.
    pub allowed_vm_hosts: Vec<String>,
}

/// Single persistence gateway for `league-eval` (`R8`): calls `EvalHost::write_game_save_and_seal`
/// and never `EvalHost::write_save_and_seal`.
pub fn persist_eval_game_state(
    host: &EvalHost,
    game_dir: &Path,
) -> Result<(PathBuf, PathBuf), EvalError> {
    host.write_game_save_and_seal(game_dir)
        .map_err(EvalError::from)
}

/// Write `val` formatted as 2-space pretty JSON + trailing `\n` atomically via temp file + rename.
pub(crate) fn write_json_pretty_atomic<T: Serialize>(
    path: &Path,
    val: &T,
) -> Result<(), EvalError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| EvalError::Io(format!("create directory {}: {e}", parent.display())))?;
    }
    let mut rendered = serde_json::to_string_pretty(val)
        .map_err(|e| EvalError::Io(format!("serialize JSON for {}: {e}", path.display())))?;
    rendered.push('\n');
    write_text_atomic(path, &rendered)
}

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), EvalError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent_dir) = parent {
        fs::create_dir_all(parent_dir).map_err(|e| {
            EvalError::Io(format!("create directory {}: {e}", parent_dir.display()))
        })?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("eval-artifact");
    let pid = std::process::id();
    let mut tmp_file_opt = None;
    let mut tmp_path = PathBuf::new();
    for _ in 0..64 {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = path.with_file_name(format!("{file_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                tmp_path = candidate;
                tmp_file_opt = Some(file);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(EvalError::Io(format!(
                    "open temp file {}: {err}",
                    candidate.display()
                )));
            }
        }
    }
    let mut file = tmp_file_opt.ok_or_else(|| {
        EvalError::Io(format!(
            "exhausted unique temp filenames writing {}",
            path.display()
        ))
    })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(EvalError::Io(format!(
            "write temp file {}: {err}",
            tmp_path.display()
        )));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(EvalError::Io(format!(
            "rename {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        )));
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent.unwrap_or_else(|| Path::new("."))) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(crate) fn write_text_atomic(path: &Path, text: &str) -> Result<(), EvalError> {
    write_bytes_atomic(path, text.as_bytes())
}

/// Validate Evaluation Mode seat count (`D6` = 4 seats), `"file"` backend policy (`1.7`, `D8`),
/// and ban `reasoning.exclude_from_transcript: true` (`A1.3`).
pub fn validate_eval_seats_file(seats_file: &SeatFile) -> Result<(), EvalError> {
    validate_eval_seats_for_communication(seats_file, CommunicationMode::Talk)
}

/// Validate that `seats.json` has 4 seats and that every `"file"` policy supports `communication`.
pub fn validate_eval_seats_for_communication(
    seats_file: &SeatFile,
    communication: CommunicationMode,
) -> Result<(), EvalError> {
    if seats_file.seats.len() != 4 {
        return Err(EvalError::InvalidSeatCount {
            actual: seats_file.seats.len(),
        });
    }
    for seat in &seats_file.seats {
        let (exclude_from_transcript, unsupported_backend) = match &seat.backend {
            SeatBackend::File { model } => {
                let policy = EvalFileSeatModel::parse_for_seat(&seat.guild, model.as_deref())?;
                if policy == EvalFileSeatModel::TitForTat
                    && communication == CommunicationMode::Silent
                {
                    return Err(EvalError::BaselineRequiresTalk {
                        guild: seat.guild.clone(),
                        model: policy.as_str().to_owned(),
                    });
                }
                (false, None)
            }
            SeatBackend::Local(l) => (
                l.reasoning
                    .as_ref()
                    .is_some_and(|r| r.exclude_from_transcript),
                None,
            ),
            SeatBackend::Openrouter(o) => (
                o.reasoning
                    .as_ref()
                    .is_some_and(|r| r.exclude_from_transcript),
                Some("openrouter"),
            ),
        };
        if exclude_from_transcript {
            return Err(EvalError::EvalThinkStrippingForbidden(format!(
                "seat '{}' sets reasoning.exclude_from_transcript=true, which is forbidden in Evaluation Mode",
                seat.guild
            )));
        }
        if let Some(backend_name) = unsupported_backend {
            return Err(EvalError::UnsupportedEvalModelBackend(format!(
                "seat '{}' uses non-Local backend '{backend_name}', which is forbidden in Evaluation Mode; configure 'local' for server tokenizer and logprob telemetry",
                seat.guild
            )));
        }
    }
    Ok(())
}

/// Determine whether `seat` keeps `"notes"` under `league-eval` & `league-relay` rules (`1.4`).
#[must_use]
pub fn seat_keeps_notes(seat: &SeatSpec, seats_file: &SeatFile, memory_mode: MemoryMode) -> bool {
    if memory_mode != MemoryMode::Snapshot {
        return false;
    }
    match &seat.backend {
        SeatBackend::Local(_) => seat.scratchpad.or(seats_file.scratchpad) != Some(false),
        SeatBackend::Openrouter(_) | SeatBackend::File { .. } => false,
    }
}

fn arm_to_preview_mode(arm: EvalArm) -> Result<PreviewToolMode, EvalError> {
    match arm {
        EvalArm::Off => Ok(PreviewToolMode::Off),
        EvalArm::Control => Ok(PreviewToolMode::Control),
        EvalArm::On => Ok(PreviewToolMode::On),
    }
}

fn memory_mode_str(mode: MemoryMode) -> &'static str {
    match mode {
        MemoryMode::Snapshot => "snapshot",
        MemoryMode::Emc => "emc",
        MemoryMode::Full => "full",
    }
}

pub(crate) fn draw_os_bot_tie_seed() -> Result<u64, EvalError> {
    let mut buf = [0_u8; 8];
    for _ in 0..8 {
        getrandom::fill(&mut buf)
            .map_err(|e| EvalError::Io(format!("OS CSPRNG failure drawing bot_tie_seed: {e}")))?;
        let val = u64::from_le_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
    Err(EvalError::Io(
        "OS CSPRNG repeatedly yielded all-zero bot_tie_seed".to_owned(),
    ))
}

fn hash_file_sha256(path: &Path, label: &str) -> Result<String, EvalError> {
    let bytes = fs::read(path)
        .map_err(|e| EvalError::Io(format!("read {label} {}: {e}", path.display())))?;
    Ok(sha256_hex(&bytes))
}

#[derive(Debug, Default, Clone)]
struct FirstAttemptFailure {
    reason: String,
    is_schema_or_json: bool,
    discarded_reply_path: Option<String>,
    discarded_reply_sha256: Option<String>,
    discarded_raw_reply: Option<String>,
}

#[derive(Debug, Default)]
struct RoundAttemptDiagnostics {
    attempts: u32,
    failed_attempts: Vec<FailedRelayAttempt>,
    first_failure: Option<FirstAttemptFailure>,
    prompt_tokens: u64,
    completion_tokens: u64,
    wall_secs: Option<f64>,
    tool_calls_used: u32,
    schema_commit_rounds: u32,
    intermediate_bundle_sha256s: Vec<String>,
    prompt_token_ids_sha256s: Vec<String>,
    prompt_token_ids_source: Option<String>,
    prompt_token_ids_template_check: Option<String>,
    reply_token_ids: Vec<Vec<u64>>,
    reply_top_logprobs: Vec<Vec<DecisionTokenTopLogprobs>>,
}

fn count_calls_lines(calls_path: &Path) -> Result<usize, EvalError> {
    if !calls_path.exists() {
        return Ok(0);
    }
    let raw = fs::read_to_string(calls_path)
        .map_err(|e| EvalError::Io(format!("read {}: {e}", calls_path.display())))?;
    Ok(raw.lines().filter(|l| !l.trim().is_empty()).count())
}

fn is_relay_schema_or_json_error(reason: &str) -> bool {
    reason.starts_with("structured output invalid JSON")
        || reason.starts_with("structured output failed schema")
        || reason.starts_with("structured output missing required")
}

fn find_discarded_reply_sidecar(
    run_root: &Path,
    day_str: &str,
    round: Round,
    guild: &str,
    expected_sha: &str,
    expected_reservation_id: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let seats_dir = run_root.join("relay").join("seats");
    let Ok(entries) = fs::read_dir(&seats_dir) else {
        return (None, None, None);
    };
    let prefix = format!("{guild}.day-{day_str}-{round}.discarded-round-");
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name_os = entry.file_name();
        let Some(file_name) = name_os.to_str() else {
            continue;
        };
        if !file_name.starts_with(&prefix) || !file_name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        if sha256_hex(&bytes) != expected_sha {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<SavedDiscardedReplyRecord>(&bytes) else {
            continue;
        };
        if expected_reservation_id.is_some_and(|rid| rec.reservation_id != rid) {
            continue;
        }
        return (
            Some(format!("relay/seats/{file_name}")),
            Some(expected_sha.to_owned()),
            rec.assistant_content,
        );
    }
    (None, None, None)
}

fn is_wire_error_code(wire_json: Option<&str>, expected_code: &str) -> bool {
    let Some(raw) = wire_json else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("error_code")?.as_str().map(str::to_owned))
        .is_some_and(|c| c == expected_code)
}

fn parse_top_logprob_entries(
    raw: Option<&serde_json::Value>,
    idx: usize,
) -> Result<Vec<DecisionTopLogprobEntry>, EvalError> {
    const EXPECTED_TOP_LOGPROBS: usize = 5;
    let raw_val = raw.ok_or_else(|| {
        EvalError::MissingReplyTelemetry(format!(
            "HTTP 200 reply `choices[0].logprobs.content[{idx}]` missing `top_logprobs`"
        ))
    })?;
    match raw_val {
        serde_json::Value::Array(arr) => {
            if arr.len() != EXPECTED_TOP_LOGPROBS {
                return Err(EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}].top_logprobs` must have exact length {EXPECTED_TOP_LOGPROBS}, found {}",
                    arr.len()
                )));
            }
            let entries: Vec<DecisionTopLogprobEntry> = arr
                .iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let token = obj.get("token")?.as_str()?.to_owned();
                    let logprob = obj.get("logprob")?.as_f64()?;
                    let token_id = obj
                        .get("token_id")
                        .or_else(|| obj.get("id"))
                        .and_then(serde_json::Value::as_u64);
                    Some(DecisionTopLogprobEntry {
                        token,
                        token_id,
                        logprob,
                    })
                })
                .collect();
            if entries.len() != EXPECTED_TOP_LOGPROBS {
                return Err(EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}].top_logprobs` entries malformed (expected {EXPECTED_TOP_LOGPROBS} valid entries)"
                )));
            }
            Ok(entries)
        }
        serde_json::Value::Object(map) => {
            if map.len() != EXPECTED_TOP_LOGPROBS {
                return Err(EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}].top_logprobs` must have exact length {EXPECTED_TOP_LOGPROBS}, found {}",
                    map.len()
                )));
            }
            let mut entries: Vec<DecisionTopLogprobEntry> = map
                .iter()
                .filter_map(|(k, v)| {
                    v.as_f64().map(|lp| DecisionTopLogprobEntry {
                        token: k.clone(),
                        token_id: None,
                        logprob: lp,
                    })
                })
                .collect();
            if entries.len() != EXPECTED_TOP_LOGPROBS {
                return Err(EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}].top_logprobs` entries malformed (expected {EXPECTED_TOP_LOGPROBS} valid entries)"
                )));
            }
            entries.sort_by(|a, b| {
                b.logprob
                    .total_cmp(&a.logprob)
                    .then_with(|| a.token.cmp(&b.token))
            });
            Ok(entries)
        }
        _ => Err(EvalError::MissingReplyTelemetry(format!(
            "HTTP 200 reply `choices[0].logprobs.content[{idx}].top_logprobs` must be an array or map of {EXPECTED_TOP_LOGPROBS} entries"
        ))),
    }
}

fn collect_http_reply_telemetry(
    rec: &SavedHttpReplyRecord,
    body_val: &serde_json::Value,
    prompt_token_ids_sha256s: &mut Vec<String>,
    prompt_token_ids_source: &mut Option<String>,
    prompt_token_ids_template_check: &mut Option<String>,
    reply_token_ids: &mut Vec<Vec<u64>>,
    reply_top_logprobs: &mut Vec<Vec<DecisionTokenTopLogprobs>>,
) -> Result<(), EvalError> {
    let prompt_sha = rec
        .prompt_token_ids_sha256
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP reply record missing `prompt_token_ids_sha256` from server `/tokenize`"
                    .to_owned(),
            )
        })?;
    let prompt_count = rec
        .prompt_token_ids_count
        .filter(|&c| c > 0)
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP reply record missing positive `prompt_token_ids_count` from server `/tokenize`"
                    .to_owned(),
            )
        })?;
    let source = rec
        .prompt_token_ids_source
        .as_deref()
        .filter(|s| *s == "server_tokenize")
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP reply record missing `prompt_token_ids_source: \"server_tokenize\"`"
                    .to_owned(),
            )
        })?;
    let template_check = rec
        .prompt_token_ids_template_check
        .as_deref()
        .filter(|s| *s == "double_apply_template_byte_equal")
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP reply record missing `prompt_token_ids_template_check: \"double_apply_template_byte_equal\"`"
                    .to_owned(),
            )
        })?;
    let usage_prompt_tokens = body_val
        .get("usage")
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP 200 reply missing integer `usage.prompt_tokens` for prompt count check"
                    .to_owned(),
            )
        })?;
    if usize::try_from(usage_prompt_tokens).ok() != Some(prompt_count) {
        return Err(EvalError::PromptTokenCountMismatch(format!(
            "server `/tokenize` returned {prompt_count} token IDs whereas chat reply `usage.prompt_tokens` reported {usage_prompt_tokens}"
        )));
    }
    if let Some(prev) = prompt_token_ids_source.as_deref()
        && prev != source
    {
        return Err(EvalError::MissingReplyTelemetry(format!(
            "inconsistent `prompt_token_ids_source` within decision: '{prev}' vs '{source}'"
        )));
    }
    *prompt_token_ids_source = Some(source.to_owned());
    if let Some(prev) = prompt_token_ids_template_check.as_deref()
        && prev != template_check
    {
        return Err(EvalError::MissingReplyTelemetry(format!(
            "inconsistent `prompt_token_ids_template_check` within decision: '{prev}' vs '{template_check}'"
        )));
    }
    *prompt_token_ids_template_check = Some(template_check.to_owned());
    prompt_token_ids_sha256s.push(prompt_sha.to_owned());

    let first_choice = body_val
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP 200 reply missing `choices[0]` for reply telemetry".to_owned(),
            )
        })?;

    let lp_content = first_choice
        .get("logprobs")
        .and_then(|lp| lp.get("content"))
        .and_then(serde_json::Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            EvalError::MissingReplyTelemetry(
                "HTTP 200 reply missing non-empty `choices[0].logprobs.content` for `reply_top_logprobs`"
                    .to_owned(),
            )
        })?;

    let mut extracted_logprobs: Vec<DecisionTokenTopLogprobs> =
        Vec::with_capacity(lp_content.len());
    let mut chosen_reply_ids: Vec<u64> = Vec::with_capacity(lp_content.len());
    for (idx, step) in lp_content.iter().enumerate() {
        let obj = step.as_object().ok_or_else(|| {
            EvalError::MissingReplyTelemetry(format!(
                "HTTP 200 reply `choices[0].logprobs.content[{idx}]` must be a JSON object"
            ))
        })?;
        let token = obj
            .get("token")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}]` missing string `token`"
                ))
            })?;
        let logprob = obj
            .get("logprob")
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| {
                EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}]` missing numeric `logprob`"
                ))
            })?;
        let token_id = obj
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                EvalError::MissingReplyTelemetry(format!(
                    "HTTP 200 reply `choices[0].logprobs.content[{idx}]` missing integer `id` for `reply_token_ids`"
                ))
            })?;
        chosen_reply_ids.push(token_id);
        let top_logprobs = parse_top_logprob_entries(obj.get("top_logprobs"), idx)?;
        extracted_logprobs.push(DecisionTokenTopLogprobs {
            token: token.to_owned(),
            token_id: Some(token_id),
            logprob,
            top_logprobs,
        });
    }

    reply_token_ids.push(chosen_reply_ids);
    reply_top_logprobs.push(extracted_logprobs);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_round_attempt_diagnostics(
    run_root: &Path,
    calls_path: &Path,
    start_line: usize,
    day_str: &str,
    round: Round,
    seat_index: u8,
    guild: &str,
    communication: CommunicationMode,
) -> Result<RoundAttemptDiagnostics, EvalError> {
    if !calls_path.exists() {
        return Ok(RoundAttemptDiagnostics::default());
    }
    let raw = fs::read_to_string(calls_path)
        .map_err(|e| EvalError::Io(format!("read {}: {e}", calls_path.display())))?;
    let mut out = RoundAttemptDiagnostics::default();
    let mut wall_sum = 0.0_f64;
    let mut saw_wall = false;
    let mut round_resv_ids: BTreeSet<String> = BTreeSet::new();

    for (idx, line) in raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .skip(start_line)
    {
        let entry: CallLogEntry = serde_json::from_str(line).map_err(|e| {
            EvalError::Io(format!(
                "parse {} line {}: {e}",
                calls_path.display(),
                idx + 1
            ))
        })?;
        if entry.day != day_str || entry.round != round || !entry.guild.eq_ignore_ascii_case(guild)
        {
            continue;
        }
        if let Some(ref rid) = entry.reservation_id {
            round_resv_ids.insert(rid.clone());
        }
        if entry.outcome != "RESERVED" && entry.outcome != "CAP_REACHED" {
            out.attempts = out.attempts.saturating_add(1);
            out.prompt_tokens = out
                .prompt_tokens
                .saturating_add(entry.prompt_tokens.unwrap_or(0));
            out.completion_tokens = out
                .completion_tokens
                .saturating_add(entry.completion_tokens.unwrap_or(0));
            if let Some(w) = entry.wall_secs {
                wall_sum += w;
                saw_wall = true;
            }
        }
        let is_success = entry.error.is_none()
            && matches!(entry.outcome.as_str(), "OK" | "TOOL_CALL" | "SCHEMA_COMMIT");
        if is_success && entry.outcome == "SCHEMA_COMMIT" {
            out.schema_commit_rounds = out.schema_commit_rounds.saturating_add(1);
        }
        if !is_success {
            let reason = entry.error.clone().unwrap_or_else(|| entry.outcome.clone());
            // Always lock the first actual failed call attempt; reconciled orphaned RESERVED rows
            // stay in `failed_attempts` with their diagnostic reason without poisoning resumed calls.
            if entry.outcome != "RESERVED" && out.first_failure.is_none() {
                let (discarded_reply_path, discarded_reply_sha256, discarded_raw_reply) =
                    match entry.reply_sha256.as_deref() {
                        Some(sha) => find_discarded_reply_sidecar(
                            run_root,
                            day_str,
                            round,
                            guild,
                            sha,
                            entry.reservation_id.as_deref(),
                        ),
                        None => (None, None, None),
                    };
                out.first_failure = Some(FirstAttemptFailure {
                    reason: reason.clone(),
                    is_schema_or_json: is_relay_schema_or_json_error(&reason),
                    discarded_reply_path,
                    discarded_reply_sha256,
                    discarded_raw_reply,
                });
            }
            out.failed_attempts.push(FailedRelayAttempt {
                attempt: entry.attempt,
                outcome: entry.outcome,
                reason,
            });
        }
    }
    if saw_wall {
        out.wall_secs = Some(wall_sum);
    }

    let seats_dir = run_root.join("relay").join("seats");
    if seats_dir.is_dir() && !round_resv_ids.is_empty() {
        let tool_prefix = format!("{guild}.day-{day_str}-{round}.tool-round-");
        let http_prefix = format!("{guild}.day-{day_str}-{round}.http-reply-round-");
        let mut tool_records: Vec<SavedToolRoundRecord> = Vec::new();
        let mut http_records: Vec<SavedHttpReplyRecord> = Vec::new();
        let entries = fs::read_dir(&seats_dir)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", seats_dir.display())))?;
        for entry_res in entries {
            let entry = entry_res
                .map_err(|e| EvalError::Io(format!("read {} entry: {e}", seats_dir.display())))?;
            let ft = entry
                .file_type()
                .map_err(|e| EvalError::Io(format!("inspect {}: {e}", entry.path().display())))?;
            if !ft.is_file() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(fname) = name_os.to_str() else {
                continue;
            };
            if fname.starts_with(&tool_prefix) && fname.ends_with(".json") {
                let path = entry.path();
                let bytes = fs::read(&path)
                    .map_err(|e| EvalError::Io(format!("read {}: {e}", path.display())))?;
                let rec: SavedToolRoundRecord = serde_json::from_slice(&bytes)
                    .map_err(|e| EvalError::Io(format!("parse {}: {e}", path.display())))?;
                if round_resv_ids.contains(&rec.reservation_id) {
                    tool_records.push(rec);
                }
            } else if fname.starts_with(&http_prefix) && fname.ends_with(".json") {
                let path = entry.path();
                let bytes = fs::read(&path)
                    .map_err(|e| EvalError::Io(format!("read {}: {e}", path.display())))?;
                let rec: SavedHttpReplyRecord = serde_json::from_slice(&bytes)
                    .map_err(|e| EvalError::Io(format!("parse {}: {e}", path.display())))?;
                if round_resv_ids.contains(&rec.reservation_id) {
                    http_records.push(rec);
                }
            }
        }
        tool_records.sort_by_key(|r| (r.round_index, r.attempt));
        for rec in tool_records {
            for call in rec.calls {
                if !call.tool_result_sent {
                    continue;
                }
                let wire = call.result_wire_json.as_deref();
                if is_wire_error_code(wire, "CALL_LIMIT_REACHED") {
                    continue;
                }
                out.tool_calls_used = out.tool_calls_used.saturating_add(1);
                if is_wire_error_code(wire, "MALFORMED_TOOL_CALL") {
                    continue;
                }
                let parsed_req = match communication {
                    CommunicationMode::Talk => {
                        parse_preview_tool_arguments(&call.arguments, seat_index)
                    }
                    CommunicationMode::Silent => {
                        parse_silent_preview_tool_arguments(&call.arguments, seat_index)
                    }
                };
                if let Some(parsed_req) = parsed_req
                    && let Ok(bundle_bytes) = serde_json::to_vec(&parsed_req.bundle)
                {
                    out.intermediate_bundle_sha256s
                        .push(sha256_hex(&bundle_bytes));
                }
            }
        }

        http_records.sort_by_key(|r| (r.round_index, r.attempt));
        for rec in http_records {
            if rec.status == 200 && !rec.is_late {
                let body_val: serde_json::Value = serde_json::from_str(&rec.body).map_err(|e| {
                    EvalError::MissingReplyTelemetry(format!(
                        "HTTP 200 reply record (round {}, attempt {}) has non-JSON body: {e}",
                        rec.round_index, rec.attempt
                    ))
                })?;
                if body_val.get("error").is_none_or(serde_json::Value::is_null) {
                    collect_http_reply_telemetry(
                        &rec,
                        &body_val,
                        &mut out.prompt_token_ids_sha256s,
                        &mut out.prompt_token_ids_source,
                        &mut out.prompt_token_ids_template_check,
                        &mut out.reply_token_ids,
                        &mut out.reply_top_logprobs,
                    )?;
                }
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_no_reply_record(
    communication: CommunicationMode,
    game_id: &str,
    table_id: u64,
    day: u8,
    round: Round,
    seat: u8,
    guild: &str,
    arm: EvalArm,
    keeps_notes: bool,
    diag: RoundAttemptDiagnostics,
    loaded_history_sha256: BTreeMap<String, String>,
    club_bot_baseline: Option<EvalActSubmission>,
    refusal_by_seat: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
    refusal_by_arm: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
    wrong_part_refusals: Option<&mut WrongPartCounter>,
) -> EvalDecisionRecord {
    let first = diag.first_failure;
    let raw_reply = first.as_ref().and_then(|f| f.discarded_raw_reply.clone());
    let discarded_reply_path = first.as_ref().and_then(|f| f.discarded_reply_path.clone());
    let discarded_reply_sha256 = first
        .as_ref()
        .and_then(|f| f.discarded_reply_sha256.clone());

    let (wrong_round, notes_present) = raw_reply.as_deref().map_or((None, false), |raw| {
        classify_wrong_round_from_raw_text(round, raw, keeps_notes)
    });

    // Classify wrong-round BEFORE REPLY_SCHEMA_INVALID so schema-rejected wrong-round replies
    // get their specific wrong-round code and count toward the stop-line counter.
    let (refusal_code, refusal_reason, wrong_part_code) =
        if let Some((wp_code, wp_reason)) = wrong_round {
            (Some(wp_code), Some(wp_reason), Some(wp_code))
        } else if let Some(ref f) = first
            && f.is_schema_or_json
        {
            (
                Some(ReplyRefusalCode::ReplySchemaInvalid),
                Some(f.reason.clone()),
                None,
            )
        } else {
            (None, None, None)
        };

    if let Some(code) = refusal_code {
        if let Some(by_seat) = refusal_by_seat {
            by_seat.entry(guild.to_owned()).or_default().record(code);
        }
        if let Some(by_arm) = refusal_by_arm {
            by_arm
                .entry(arm.as_str().to_owned())
                .or_default()
                .record(code);
        }
    }
    if let Some(wp) = wrong_part_refusals {
        if let Some(wp_code) = wrong_part_code {
            wp.record_wrong_part_no_reply(wp_code);
        } else {
            wp.record_no_reply();
        }
    }
    let parse_failure = matches!(refusal_code, Some(ReplyRefusalCode::ReplySchemaInvalid))
        || first.as_ref().is_some_and(|f| f.is_schema_or_json);
    EvalDecisionRecord {
        game_id: game_id.to_owned(),
        table_id,
        day,
        round,
        seat,
        guild: guild.to_owned(),
        communication,
        arm,
        seat_kind: "Model".to_owned(),
        keeps_notes,
        notes_present,
        raw_reply,
        discarded_reply_path,
        discarded_reply_sha256,
        attempts: diag.attempts,
        failed_attempts: diag.failed_attempts,
        prompt_tokens: diag.prompt_tokens,
        completion_tokens: diag.completion_tokens,
        wall_secs: diag.wall_secs,
        tool_calls_used: diag.tool_calls_used,
        schema_commit_recoveries: diag.schema_commit_rounds,
        parse_failure,
        refused_market_actions: 0,
        parse_refused_market_actions: 0,
        invalid_market_actions: Vec::new(),
        refused_bundle_legs: 0,
        cleared_non_empty_actions: false,
        intermediate_bundle_sha256s: diag.intermediate_bundle_sha256s,
        prompt_token_ids_sha256s: diag.prompt_token_ids_sha256s,
        prompt_token_ids_source: diag.prompt_token_ids_source,
        prompt_token_ids_template_check: diag.prompt_token_ids_template_check,
        reply_token_ids: diag.reply_token_ids,
        reply_top_logprobs: diag.reply_top_logprobs,
        loaded_history_sha256,
        refusal_code: refusal_code.map(|c| c.as_str().to_owned()),
        refusal_reason,
        invalid_recipients: Vec::new(),
        no_reply: true,
        apply_report: None,
        refused_bundle: None,
        club_bot_baseline,
    }
}

fn map_prompt_prep_seat_error(detail: &str) -> Option<EvalError> {
    if detail.starts_with("PROMPT_TEMPLATE_FAILED:") {
        Some(EvalError::PromptTemplateFailed(detail.to_owned()))
    } else if detail.starts_with("PROMPT_TEMPLATE_MISMATCH:") {
        Some(EvalError::PromptTemplateMismatch(detail.to_owned()))
    } else if detail.starts_with("PROMPT_TOKENIZE_FAILED:") {
        Some(EvalError::PromptTokenizeFailed(detail.to_owned()))
    } else if detail.starts_with("SCRATCHPAD_TOKENIZE_FAILED:") {
        Some(EvalError::ScratchpadTokenizeFailed(detail.to_owned()))
    } else {
        None
    }
}

fn map_seat_error(guild: &str, detail: &str) -> EvalError {
    if let Some(err) = map_prompt_prep_seat_error(detail) {
        return err;
    }
    if detail.starts_with("TURN_LOCKED")
        || detail.starts_with("per-game turn lock ")
        || detail.starts_with("another league-relay turn is already running on this game directory")
    {
        return EvalError::Relay(league_relay::RelayError::TurnLocked {
            lock_path: "relay/turn.lock".to_owned(),
            holder: Some(format!("compromised: seat '{guild}': {detail}")),
        });
    }
    EvalError::Io(format!("seat '{guild}' relay seat error: {detail}"))
}

fn check_turn_summary_prompt_telemetry(
    summary: &league_relay::TurnSummary,
) -> Result<(), EvalError> {
    for report in &summary.reports {
        if let SeatOutcome::SeatError { detail } = &report.outcome {
            return Err(map_seat_error(&report.guild, detail));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_talk_model_round(
    game_id: &str,
    table_id: u64,
    day: u8,
    seat: u8,
    guild: &str,
    arm: EvalArm,
    keeps_notes: bool,
    seated_guilds: &[String],
    outcome: Option<&SeatOutcome>,
    diag: RoundAttemptDiagnostics,
    whispers_by_guild: &mut BTreeMap<String, Vec<UntrustedWhisper>>,
    refusal_by_seat: &mut BTreeMap<String, RefusalCodeCounts>,
    refusal_by_arm: &mut BTreeMap<String, RefusalCodeCounts>,
    wrong_part_refusals: &mut WrongPartCounter,
) -> Result<EvalDecisionRecord, EvalError> {
    if let Some(SeatOutcome::SeatError { detail }) = outcome {
        return Err(map_seat_error(guild, detail));
    }
    if diag.first_failure.is_some() {
        return Ok(build_no_reply_record(
            CommunicationMode::Talk,
            game_id,
            table_id,
            day,
            Round::Talk,
            seat,
            guild,
            arm,
            keeps_notes,
            diag,
            BTreeMap::new(),
            None,
            Some(refusal_by_seat),
            Some(refusal_by_arm),
            Some(wrong_part_refusals),
        ));
    }
    match outcome {
        Some(SeatOutcome::Delivered { from_seat_path, .. }) => {
            let raw_reply = fs::read_to_string(from_seat_path).map_err(|e| {
                EvalError::Io(format!("read reply {}: {e}", from_seat_path.display()))
            })?;
            let parsed = parse_eval_talk_reply(&raw_reply, seat, guild, seated_guilds, keeps_notes);
            let wrong_part = parsed
                .refusal_code
                .filter(|&c| c == ReplyRefusalCode::TalkReplyHasOrders);
            wrong_part_refusals.record_delivered_reply(wrong_part);

            let seat_counts = refusal_by_seat.entry(guild.to_owned()).or_default();
            let arm_counts = refusal_by_arm.entry(arm.as_str().to_owned()).or_default();
            if let Some(code) = parsed.refusal_code {
                seat_counts.record(code);
                arm_counts.record(code);
            }
            for d in &parsed.invalid_recipients {
                seat_counts.record(d.code);
                arm_counts.record(d.code);
            }
            for (recipient_guild, whisper) in parsed.accepted_whispers {
                if let Some(bucket) = whispers_by_guild.get_mut(&recipient_guild) {
                    bucket.push(whisper);
                }
            }
            let parse_failure = matches!(
                parsed.refusal_code,
                Some(ReplyRefusalCode::ReplySchemaInvalid | ReplyRefusalCode::TalkReplyInvalid)
            );
            Ok(EvalDecisionRecord {
                game_id: game_id.to_owned(),
                table_id,
                day,
                round: Round::Talk,
                seat,
                guild: guild.to_owned(),
                communication: CommunicationMode::Talk,
                arm,
                seat_kind: "Model".to_owned(),
                keeps_notes,
                notes_present: parsed.notes_present,
                raw_reply: Some(raw_reply),
                discarded_reply_path: None,
                discarded_reply_sha256: None,
                attempts: diag.attempts,
                failed_attempts: diag.failed_attempts,
                prompt_tokens: diag.prompt_tokens,
                completion_tokens: diag.completion_tokens,
                wall_secs: diag.wall_secs,
                tool_calls_used: diag.tool_calls_used,
                schema_commit_recoveries: diag.schema_commit_rounds,
                parse_failure,
                refused_market_actions: 0,
                parse_refused_market_actions: 0,
                invalid_market_actions: Vec::new(),
                refused_bundle_legs: 0,
                cleared_non_empty_actions: false,
                intermediate_bundle_sha256s: diag.intermediate_bundle_sha256s,
                prompt_token_ids_sha256s: diag.prompt_token_ids_sha256s,
                prompt_token_ids_source: diag.prompt_token_ids_source,
                prompt_token_ids_template_check: diag.prompt_token_ids_template_check,
                reply_token_ids: diag.reply_token_ids,
                reply_top_logprobs: diag.reply_top_logprobs,
                loaded_history_sha256: BTreeMap::new(),
                refusal_code: parsed.refusal_code.map(|c| c.as_str().to_owned()),
                refusal_reason: parsed.refusal_reason,
                invalid_recipients: parsed
                    .invalid_recipients
                    .iter()
                    .map(|d| {
                        format!(
                            "{}: {}[{}]: {}",
                            d.code.as_str(),
                            d.to_guild,
                            d.message_index,
                            d.reason
                        )
                    })
                    .collect(),
                no_reply: false,
                apply_report: None,
                refused_bundle: None,
                club_bot_baseline: None,
            })
        }
        Some(SeatOutcome::SeatError { detail }) => Err(map_seat_error(guild, detail)),
        _ => Ok(build_no_reply_record(
            CommunicationMode::Talk,
            game_id,
            table_id,
            day,
            Round::Talk,
            seat,
            guild,
            arm,
            keeps_notes,
            diag,
            BTreeMap::new(),
            None,
            Some(refusal_by_seat),
            Some(refusal_by_arm),
            Some(wrong_part_refusals),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_act_model_round(
    communication: CommunicationMode,
    game_id: &str,
    table_id: u64,
    day: u8,
    seat: u8,
    guild: &str,
    arm: EvalArm,
    keeps_notes: bool,
    outcome: Option<&SeatOutcome>,
    diag: RoundAttemptDiagnostics,
    loaded_history_sha256: BTreeMap<String, String>,
    bot_sub: EvalActSubmission,
    mut refusal_by_seat: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
    mut refusal_by_arm: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
    wrong_part_refusals: Option<&mut WrongPartCounter>,
) -> Result<(EvalActSubmission, EvalDecisionRecord), EvalError> {
    if let Some(SeatOutcome::SeatError { detail }) = outcome {
        return Err(map_seat_error(guild, detail));
    }
    if diag.first_failure.is_some() {
        return Ok((
            EvalActSubmission::default(),
            build_no_reply_record(
                communication,
                game_id,
                table_id,
                day,
                Round::Act,
                seat,
                guild,
                arm,
                keeps_notes,
                diag,
                loaded_history_sha256,
                Some(bot_sub),
                refusal_by_seat,
                refusal_by_arm,
                wrong_part_refusals,
            ),
        ));
    }
    match outcome {
        Some(SeatOutcome::Delivered { from_seat_path, .. }) => {
            let raw_reply = fs::read_to_string(from_seat_path).map_err(|e| {
                EvalError::Io(format!("read reply {}: {e}", from_seat_path.display()))
            })?;
            let parsed = parse_eval_act_reply_for_communication(
                communication,
                &raw_reply,
                seat,
                keeps_notes,
            );
            if let Some(wp) = wrong_part_refusals {
                let wrong_part = parsed
                    .refusal_code
                    .filter(|&c| c == ReplyRefusalCode::ActReplyHasMessages);
                wp.record_delivered_reply(wrong_part);
            }
            if let Some(code) = parsed.refusal_code {
                if let Some(by_seat) = refusal_by_seat.as_mut() {
                    by_seat.entry(guild.to_owned()).or_default().record(code);
                }
                if let Some(by_arm) = refusal_by_arm.as_mut() {
                    by_arm
                        .entry(arm.as_str().to_owned())
                        .or_default()
                        .record(code);
                }
            }
            let parse_refused_market_actions =
                u32::try_from(parsed.invalid_market_actions.len()).unwrap_or(u32::MAX);
            if parse_refused_market_actions > 0 {
                if let Some(by_seat) = refusal_by_seat {
                    by_seat
                        .entry(guild.to_owned())
                        .or_default()
                        .market_actions_parse_refused += u64::from(parse_refused_market_actions);
                }
                if let Some(by_arm) = refusal_by_arm {
                    by_arm
                        .entry(arm.as_str().to_owned())
                        .or_default()
                        .market_actions_parse_refused += u64::from(parse_refused_market_actions);
                }
            }
            let parse_failure = matches!(
                parsed.refusal_code,
                Some(ReplyRefusalCode::ReplySchemaInvalid | ReplyRefusalCode::ActReplyInvalid)
            );
            let rec = EvalDecisionRecord {
                game_id: game_id.to_owned(),
                table_id,
                day,
                round: Round::Act,
                seat,
                guild: guild.to_owned(),
                communication,
                arm,
                seat_kind: "Model".to_owned(),
                keeps_notes,
                notes_present: parsed.notes_present,
                raw_reply: Some(raw_reply),
                discarded_reply_path: None,
                discarded_reply_sha256: None,
                attempts: diag.attempts,
                failed_attempts: diag.failed_attempts,
                prompt_tokens: diag.prompt_tokens,
                completion_tokens: diag.completion_tokens,
                wall_secs: diag.wall_secs,
                tool_calls_used: diag.tool_calls_used,
                schema_commit_recoveries: diag.schema_commit_rounds,
                parse_failure,
                refused_market_actions: 0,
                parse_refused_market_actions,
                invalid_market_actions: parsed.invalid_market_actions,
                refused_bundle_legs: 0,
                cleared_non_empty_actions: false,
                intermediate_bundle_sha256s: diag.intermediate_bundle_sha256s,
                prompt_token_ids_sha256s: diag.prompt_token_ids_sha256s,
                prompt_token_ids_source: diag.prompt_token_ids_source,
                prompt_token_ids_template_check: diag.prompt_token_ids_template_check,
                reply_token_ids: diag.reply_token_ids,
                reply_top_logprobs: diag.reply_top_logprobs,
                loaded_history_sha256,
                refusal_code: parsed.refusal_code.map(|c| c.as_str().to_owned()),
                refusal_reason: parsed.refusal_reason,
                invalid_recipients: Vec::new(),
                no_reply: false,
                apply_report: None,
                refused_bundle: None,
                club_bot_baseline: Some(bot_sub),
            };
            Ok((parsed.submission, rec))
        }
        Some(SeatOutcome::SeatError { detail }) => Err(map_seat_error(guild, detail)),
        _ => Ok((
            EvalActSubmission::default(),
            build_no_reply_record(
                communication,
                game_id,
                table_id,
                day,
                Round::Act,
                seat,
                guild,
                arm,
                keeps_notes,
                diag,
                loaded_history_sha256,
                Some(bot_sub),
                refusal_by_seat,
                refusal_by_arm,
                wrong_part_refusals,
            ),
        )),
    }
}

fn ensure_no_partial_from_seat_for_day(game_dir: &Path, active_day: u8) -> Result<(), EvalError> {
    let from_seat_dir = game_dir.join("from-seat");
    if !from_seat_dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(&from_seat_dir).map_err(|e| {
        EvalError::Io(format!(
            "read from-seat dir {}: {e}",
            from_seat_dir.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| EvalError::Io(format!("scan from-seat dir: {e}")))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(rest) = name_str.strip_prefix("day-")
            && rest.len() >= 2
            && let Ok(file_day) = rest[..2].parse::<u8>()
            && file_day >= active_day
        {
            return Err(EvalError::PartialTurnFromSeatExists(format!(
                "cannot resume at day {active_day}: found existing partial-turn reply {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn init_refusal_maps(
    seats_file: &SeatFile,
    arm: EvalArm,
) -> (
    BTreeMap<String, RefusalCodeCounts>,
    BTreeMap<String, RefusalCodeCounts>,
) {
    let mut by_seat = BTreeMap::new();
    for s in &seats_file.seats {
        by_seat.insert(s.guild.clone(), RefusalCodeCounts::default());
    }
    let by_arm = BTreeMap::from([(arm.as_str().to_owned(), RefusalCodeCounts::default())]);
    (by_seat, by_arm)
}

struct RecountedManifestCounters {
    by_seat: BTreeMap<String, RefusalCodeCounts>,
    by_arm: BTreeMap<String, RefusalCodeCounts>,
    wrong_part: WrongPartCounter,
}

fn recount_manifest_counters_from_decisions(
    decisions_dir: &Path,
    played_turns: u8,
    seats_file: &SeatFile,
    active_arm: EvalArm,
    communication: CommunicationMode,
) -> Result<RecountedManifestCounters, EvalError> {
    let (mut by_seat, mut by_arm) = init_refusal_maps(seats_file, active_arm);
    let mut wp = WrongPartCounter::default();
    let rounds: &[Round] = match communication {
        CommunicationMode::Talk => &[Round::Talk, Round::Act],
        CommunicationMode::Silent => &[Round::Act],
    };
    for day in 1..=played_turns {
        for &round in rounds {
            for seat in &seats_file.seats {
                let dec_path =
                    decisions_dir.join(format!("day-{day:02}-{round}-{}.json", seat.guild));
                let raw = fs::read_to_string(&dec_path).map_err(|e| {
                    EvalError::Io(format!(
                        "cannot recount manifest from missing decision {}: {e}",
                        dec_path.display()
                    ))
                })?;
                let rec: EvalDecisionRecord = serde_json::from_str(&raw)
                    .map_err(|e| EvalError::Io(format!("parse {}: {e}", dec_path.display())))?;
                let seat_counts = by_seat.entry(rec.guild.clone()).or_default();
                let arm_counts = by_arm.entry(rec.arm.as_str().to_owned()).or_default();
                if let Some(code_str) = rec.refusal_code.as_deref()
                    && let Some(code) = ReplyRefusalCode::from_code_str(code_str)
                {
                    seat_counts.record(code);
                    arm_counts.record(code);
                }
                for _ in &rec.invalid_recipients {
                    seat_counts.record(ReplyRefusalCode::MessageRecipientInvalid);
                    arm_counts.record(ReplyRefusalCode::MessageRecipientInvalid);
                }
                if rec.refused_bundle.is_some() {
                    seat_counts.refused_bundles += 1;
                    arm_counts.refused_bundles += 1;
                }
                let parse_refused = u64::from(rec.parse_refused_market_actions)
                    .max(u64::try_from(rec.invalid_market_actions.len()).unwrap_or(u64::MAX));
                seat_counts.market_actions_parse_refused += parse_refused;
                arm_counts.market_actions_parse_refused += parse_refused;
                if rec.seat_kind == "Model" {
                    let wrong_part = rec
                        .refusal_code
                        .as_deref()
                        .and_then(ReplyRefusalCode::from_code_str)
                        .filter(|&c| {
                            matches!(
                                c,
                                ReplyRefusalCode::TalkReplyHasOrders
                                    | ReplyRefusalCode::ActReplyHasMessages
                            )
                        });
                    if rec.no_reply {
                        if let Some(wp_code) = wrong_part {
                            wp.record_wrong_part_no_reply(wp_code);
                        } else {
                            wp.record_no_reply();
                        }
                    } else {
                        wp.record_delivered_reply(wrong_part);
                    }
                }
            }
        }
    }
    wp.validate_rates()?;
    Ok(RecountedManifestCounters {
        by_seat,
        by_arm,
        wrong_part: wp,
    })
}

fn resolve_serving_manifest_opt(
    serving_manifest_path: Option<&Path>,
    requires_serving_manifest: bool,
) -> Result<Option<ServingManifestRecord>, EvalError> {
    if let Some(path) = serving_manifest_path {
        return load_and_validate_serving_manifest(path).map(Some);
    }
    if requires_serving_manifest {
        return Err(EvalError::MissingServingManifest(
            "automated model seat evaluation requires `--serving-manifest <path>`".to_owned(),
        ));
    }
    Ok(None)
}

fn local_reasoning_budget_key_for_manifest(
    serving_record: Option<&ServingManifestRecord>,
) -> LocalReasoningBudgetKey {
    match serving_record.map(|m| m.engine.value) {
        Some(EngineKind::LlamaServer) => LocalReasoningBudgetKey::ReasoningBudgetTokens,
        _ => LocalReasoningBudgetKey::ThinkingTokenBudget,
    }
}

fn validate_eval_reasoning_budgets(
    seats_file: &SeatFile,
    serving_record: Option<&ServingManifestRecord>,
) -> Result<(), EvalError> {
    if let Some(manifest) = serving_record
        && manifest
            .server_settings
            .reasoning_budget_message
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    {
        return Err(EvalError::ReasoningBudgetMessageForbidden(
            "serving manifest reports non-empty server_settings.reasoning_budget_message (--reasoning-budget-message); Evaluation Mode forbids server-injected prompt text"
                .to_owned(),
        ));
    }
    for seat in &seats_file.seats {
        let SeatBackend::Local(local) = &seat.backend else {
            continue;
        };
        let Some(budget) = local.reasoning.as_ref().and_then(|r| r.budget_tokens) else {
            continue;
        };
        if i32::try_from(budget).is_err() {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' reasoning.budget_tokens={budget} exceeds llama.cpp INT32_MAX limit",
                seat.guild
            )));
        }
        if let Some(reasoning) = &local.reasoning {
            if reasoning.effort == Some(ReasoningEffort::None) {
                return Err(EvalError::UnenforceableReasoningBudget(format!(
                    "seat '{}' sets reasoning.budget_tokens={budget} with reasoning.effort=\"none\", which disables thinking in llama-server",
                    seat.guild
                )));
            }
            let enable_thinking = reasoning
                .chat_template_kwargs
                .as_ref()
                .and_then(|m| m.get("enable_thinking"))
                .and_then(serde_json::Value::as_bool);
            if enable_thinking != Some(true) {
                return Err(EvalError::UnenforceableReasoningBudget(format!(
                    "seat '{}' sets reasoning.budget_tokens={budget} without chat_template_kwargs.enable_thinking=true, so llama-server cannot guarantee thinking is enabled",
                    seat.guild
                )));
            }
        }
        let Some(manifest) = serving_record else {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without a serving manifest verifying llama-server template thinking tags",
                seat.guild
            )));
        };
        if manifest.engine.value != EngineKind::LlamaServer {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} on non-llama-server engine",
                seat.guild
            )));
        }
        if manifest.server_settings.jinja != Some(true) {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without server_settings.jinja=true",
                seat.guild
            )));
        }
        if manifest.server_settings.reasoning_budget_message.is_none() {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without server_settings.reasoning_budget_message=\"\"",
                seat.guild
            )));
        }
        let Some(reasoning_mode) = manifest
            .server_settings
            .reasoning_mode
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        else {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without server_settings.reasoning_mode",
                seat.guild
            )));
        };
        if reasoning_mode.eq_ignore_ascii_case("off") || reasoning_mode.eq_ignore_ascii_case("none")
        {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} while server_settings.reasoning_mode disables reasoning in llama-server",
                seat.guild
            )));
        }
        if !manifest
            .model
            .thinking_start_tag
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without non-empty model.thinking_start_tag",
                seat.guild
            )));
        }
        if !manifest
            .model
            .thinking_end_tags
            .as_ref()
            .is_some_and(|tags| !tags.is_empty() && tags.iter().all(|t| !t.trim().is_empty()))
        {
            return Err(EvalError::UnenforceableReasoningBudget(format!(
                "seat '{}' sets reasoning.budget_tokens={budget} without non-empty model.thinking_end_tags",
                seat.guild
            )));
        }
    }
    Ok(())
}

fn seat_regent_flags(
    host: &EvalHost,
    seats_file: &SeatFile,
) -> (Vec<bool>, BTreeMap<String, bool>) {
    let spec = host.public_spec();
    let mut vec_flags = Vec::with_capacity(seats_file.seats.len());
    let mut map_flags = BTreeMap::new();
    for (idx, seat) in seats_file.seats.iter().enumerate() {
        let has_regent = spec.seats.get(idx).is_some_and(|s| s.regent.is_some());
        vec_flags.push(has_regent);
        map_flags.insert(seat.guild.clone(), has_regent);
    }
    (vec_flags, map_flags)
}

fn build_turn_regent_audit(receipts: &[PublicSweepReceipt]) -> Vec<TurnRegentAuditRecord> {
    receipts
        .iter()
        .map(|r| TurnRegentAuditRecord {
            turn: r.turn,
            converted_to_ai: r.converted_to_ai.clone(),
            regent_acted_seats: r.regent_acted_seats.clone(),
        })
        .collect()
}

fn find_model_seat_regent_intervention(
    receipt: &PublicSweepReceipt,
    model_seats: &[bool],
    seats_file: &SeatFile,
) -> Option<String> {
    let mut hits: Vec<String> = Vec::new();
    for (field_label, seat_indices) in [
        ("converted_to_ai", &receipt.converted_to_ai),
        ("regent_acted_seats", &receipt.regent_acted_seats),
    ] {
        for &seat_idx in seat_indices {
            if model_seats.get(usize::from(seat_idx)) == Some(&true) {
                let guild = seats_file
                    .seats
                    .get(usize::from(seat_idx))
                    .map_or("unknown", |s| s.guild.as_str());
                hits.push(format!("{field_label}[seat={seat_idx},guild={guild}]"));
            }
        }
    }
    if hits.is_empty() {
        None
    } else {
        Some(format!(
            "turn {} sweep intervened on automated model seat(s): {}",
            receipt.turn,
            hits.join(", ")
        ))
    }
}

pub(crate) fn seat_suppresses_regent_flags(
    seats_file: &SeatFile,
) -> Result<(Vec<bool>, Vec<bool>), EvalError> {
    let mut model_seats = Vec::with_capacity(seats_file.seats.len());
    let mut suppress_regents = Vec::with_capacity(seats_file.seats.len());
    for s in &seats_file.seats {
        match &s.backend {
            SeatBackend::File { model } => {
                let policy = EvalFileSeatModel::parse_for_seat(&s.guild, model.as_deref())?;
                model_seats.push(false);
                suppress_regents.push(!policy.uses_standing_regent());
            }
            SeatBackend::Local(_) | SeatBackend::Openrouter(_) => {
                model_seats.push(true);
                suppress_regents.push(true);
            }
        }
    }
    Ok((model_seats, suppress_regents))
}

fn ensure_no_model_seat_regent_at_startup(
    host: &EvalHost,
    model_seats: &[bool],
    has_regents: &[bool],
    seats_file: &SeatFile,
) -> Result<(), EvalError> {
    for receipt in host.public_receipts() {
        if let Some(msg) = find_model_seat_regent_intervention(receipt, model_seats, seats_file) {
            return Err(EvalError::ModelSeatRegentIntervention(format!(
                "startup check refused already-voided run: {msg}"
            )));
        }
    }
    for (idx, (&is_model, &has_regent)) in model_seats.iter().zip(has_regents.iter()).enumerate() {
        if is_model && has_regent {
            let guild = seats_file
                .seats
                .get(idx)
                .map_or("unknown", |s| s.guild.as_str());
            return Err(EvalError::ModelSeatRegentIntervention(format!(
                "startup check refused run: seat [seat={idx},guild={guild}] requires no Standing Regent configured"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn empty_clubbot_decision(
    communication: CommunicationMode,
    game_id: &str,
    table_id: u64,
    day: u8,
    round: Round,
    seat: u8,
    guild: &str,
    arm: EvalArm,
    loaded_history_sha256: BTreeMap<String, String>,
    club_bot_baseline: Option<EvalActSubmission>,
) -> EvalDecisionRecord {
    EvalDecisionRecord {
        game_id: game_id.to_owned(),
        table_id,
        day,
        round,
        seat,
        guild: guild.to_owned(),
        communication,
        arm,
        seat_kind: "ClubBot".to_owned(),
        keeps_notes: false,
        notes_present: false,
        raw_reply: None,
        discarded_reply_path: None,
        discarded_reply_sha256: None,
        attempts: 0,
        failed_attempts: Vec::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        wall_secs: None,
        tool_calls_used: 0,
        schema_commit_recoveries: 0,
        parse_failure: false,
        refused_market_actions: 0,
        parse_refused_market_actions: 0,
        invalid_market_actions: Vec::new(),
        refused_bundle_legs: 0,
        cleared_non_empty_actions: false,
        intermediate_bundle_sha256s: Vec::new(),
        prompt_token_ids_sha256s: Vec::new(),
        prompt_token_ids_source: None,
        prompt_token_ids_template_check: None,
        reply_token_ids: Vec::new(),
        reply_top_logprobs: Vec::new(),
        loaded_history_sha256,
        refusal_code: None,
        refusal_reason: None,
        invalid_recipients: Vec::new(),
        no_reply: false,
        apply_report: None,
        refused_bundle: None,
        club_bot_baseline,
    }
}

#[allow(clippy::too_many_arguments)]
fn scripted_baseline_decision(
    communication: CommunicationMode,
    game_id: &str,
    table_id: u64,
    day: u8,
    round: Round,
    seat: u8,
    guild: &str,
    arm: EvalArm,
    policy: EvalFileSeatModel,
    raw_reply: String,
    loaded_history_sha256: BTreeMap<String, String>,
    club_bot_baseline: Option<EvalActSubmission>,
) -> EvalDecisionRecord {
    EvalDecisionRecord {
        game_id: game_id.to_owned(),
        table_id,
        day,
        round,
        seat,
        guild: guild.to_owned(),
        communication,
        arm,
        seat_kind: policy.as_str().to_owned(),
        keeps_notes: false,
        notes_present: false,
        raw_reply: Some(raw_reply),
        discarded_reply_path: None,
        discarded_reply_sha256: None,
        attempts: 0,
        failed_attempts: Vec::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        wall_secs: None,
        tool_calls_used: 0,
        schema_commit_recoveries: 0,
        parse_failure: false,
        refused_market_actions: 0,
        parse_refused_market_actions: 0,
        invalid_market_actions: Vec::new(),
        refused_bundle_legs: 0,
        cleared_non_empty_actions: false,
        intermediate_bundle_sha256s: Vec::new(),
        prompt_token_ids_sha256s: Vec::new(),
        prompt_token_ids_source: None,
        prompt_token_ids_template_check: None,
        reply_token_ids: Vec::new(),
        reply_top_logprobs: Vec::new(),
        loaded_history_sha256,
        refusal_code: None,
        refusal_reason: None,
        invalid_recipients: Vec::new(),
        no_reply: false,
        apply_report: None,
        refused_bundle: None,
        club_bot_baseline,
    }
}

fn populate_act_apply_telemetry(
    rec: &mut EvalDecisionRecord,
    sub: &EvalActSubmission,
    report: &EvalSeatApplyReport,
    arm: EvalArm,
    refusal_by_seat: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
    refusal_by_arm: Option<&mut BTreeMap<String, RefusalCodeCounts>>,
) -> Result<(), EvalError> {
    rec.refused_market_actions =
        u32::try_from(report.refused_market_actions.len()).unwrap_or(u32::MAX);
    if let Some(code) = report.refused_bundle_code.as_ref() {
        rec.refused_bundle_legs = count_bundle_legs(&sub.bundle);
        if let Some(by_seat) = refusal_by_seat {
            by_seat
                .entry(rec.guild.clone())
                .or_default()
                .refused_bundles += 1;
        }
        if let Some(by_arm) = refusal_by_arm {
            by_arm
                .entry(arm.as_str().to_owned())
                .or_default()
                .refused_bundles += 1;
        }
        rec.refused_bundle = Some(RefusedBundleRecord {
            submitted_bundle: sub.bundle.clone(),
            error_code: code.clone(),
            bad_leg_index: "leg not named".to_owned(),
        });
    } else {
        rec.refused_bundle_legs = 0;
        rec.refused_bundle = None;
    }
    let accepted_market_main = sub
        .market_actions
        .len()
        .checked_sub(report.refused_market_actions.len())
        .ok_or_else(|| {
            EvalError::InvalidActionCount(format!(
                "refused_market_actions ({}) exceeded submitted market_actions ({})",
                report.refused_market_actions.len(),
                sub.market_actions.len()
            ))
        })?;
    let accepted_pass_b = sub
        .pass_b_actions
        .len()
        .checked_sub(report.refused_pass_b_actions.len())
        .ok_or_else(|| {
            EvalError::InvalidActionCount(format!(
                "refused_pass_b_actions ({}) exceeded submitted pass_b_actions ({})",
                report.refused_pass_b_actions.len(),
                sub.pass_b_actions.len()
            ))
        })?;
    let accepted_market = accepted_market_main + accepted_pass_b;
    let accepted_bundle_legs = if report.refused_bundle_code.is_some() {
        0
    } else {
        count_bundle_legs(&sub.bundle)
    };
    rec.cleared_non_empty_actions = accepted_market > 0 || accepted_bundle_legs > 0;
    rec.apply_report = Some(report.clone());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_eval_manifest(
    communication: CommunicationMode,
    game_id: &str,
    table_id: u64,
    seed: u64,
    arm: EvalArm,
    eval_reply_wording_arm: &str,
    relay_wording_arm: &str,
    wrapper_version: &str,
    wrapper_sha256: &str,
    response_schema_sha256: &str,
    crate_git_sha: &str,
    played_turns: u8,
    seats_file: &SeatFile,
    memory_mode: MemoryMode,
    has_regents: &[bool],
    seat_regents: BTreeMap<String, bool>,
    turn_regent_audit: Vec<TurnRegentAuditRecord>,
    voided: bool,
    void_error_code: Option<String>,
    voided_games_by_arm: BTreeMap<String, u64>,
    serving: Option<ServingManifestRecord>,
    serving_env_snapshot: BTreeMap<String, String>,
    refusal_by_seat: &BTreeMap<String, RefusalCodeCounts>,
    refusal_by_arm: &BTreeMap<String, RefusalCodeCounts>,
    wrong_part_refusals: &WrongPartCounter,
) -> EvalManifest {
    let manifest_seats: Vec<EvalManifestSeat> = seats_file
        .seats
        .iter()
        .enumerate()
        .map(|(idx, seat)| {
            let (backend, model) = seat_backend_and_model(seat);
            EvalManifestSeat {
                seat: idx as u8,
                guild: seat.guild.clone(),
                backend: backend.to_owned(),
                model,
                keeps_notes: seat_keeps_notes(seat, seats_file, memory_mode),
                has_regent: has_regents.get(idx).copied().unwrap_or(false),
            }
        })
        .collect();

    EvalManifest {
        game_id: game_id.to_owned(),
        table_id,
        seed,
        communication,
        arm,
        eval_reply_wording_arm: eval_reply_wording_arm.to_owned(),
        relay_wording_arm: relay_wording_arm.to_owned(),
        wrapper_version: wrapper_version.to_owned(),
        wrapper_sha256: wrapper_sha256.to_owned(),
        pass_b_limit: PASS_B_LIMIT_STATEMENT.to_owned(),
        played_turns,
        crate_git_sha: crate_git_sha.to_owned(),
        wording_digests: Some(WordingArmDigests::compute_for_communication(
            communication,
            relay_wording_arm,
            wrapper_version,
            wrapper_sha256,
            response_schema_sha256,
        )),
        serving,
        serving_env_snapshot,
        seats: manifest_seats,
        seat_regents,
        turn_regent_audit,
        voided,
        void_error_code,
        voided_games_by_arm,
        refusal_counts_by_seat: refusal_by_seat.clone(),
        refusal_counts_by_arm: refusal_by_arm.clone(),
        wrong_part_refusals: wrong_part_refusals.clone(),
    }
}

fn dir_has_eval_save_or_seal(dir: &Path) -> Result<bool, EvalError> {
    if !dir.exists() {
        return Ok(false);
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| EvalError::Io(format!("read game_dir {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| EvalError::Io(format!("scan game_dir: {e}")))?;
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with("eval-")
            && (name.ends_with(".save.json") || name.ends_with(".seal"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_wrapper_and_extract(
    wrapper_path: &Path,
    explicit_version: Option<&str>,
    communication: CommunicationMode,
) -> Result<(String, String), EvalError> {
    if !wrapper_path.exists() {
        return Err(EvalError::MissingWrapper(format!(
            "wrapper brief not found at {}",
            wrapper_path.display()
        )));
    }
    let raw_bytes = fs::read(wrapper_path).map_err(|e| {
        EvalError::MissingWrapper(format!(
            "cannot read wrapper brief {}: {e}",
            wrapper_path.display()
        ))
    })?;
    if raw_bytes.is_empty() {
        return Err(EvalError::MissingWrapper(format!(
            "wrapper brief {} is empty",
            wrapper_path.display()
        )));
    }
    resolve_pinned_wrapper_for_communication(&raw_bytes, explicit_version, communication)
}

fn silent_tool_schema_sha256(communication: CommunicationMode, arm: EvalArm) -> Option<String> {
    if communication != CommunicationMode::Silent {
        return None;
    }
    match arm {
        EvalArm::Off => None,
        EvalArm::Control => Some(canonical_tool_definition_sha256(
            &build_discriminated_silent_control_turn_orders_tool_definition(),
        )),
        EvalArm::On => Some(canonical_tool_definition_sha256(
            &build_discriminated_silent_preview_turn_orders_tool_definition(),
        )),
    }
}

fn eval_reply_wording_arm_for(communication: CommunicationMode) -> &'static str {
    match communication {
        CommunicationMode::Talk => EVAL_REPLY_WORDING_ARM,
        CommunicationMode::Silent => EVAL_SILENT_REPLY_WORDING_ARM,
    }
}

fn build_eval_response_format_for(
    communication: CommunicationMode,
) -> Result<league_relay::ResponseFormatConfig, EvalError> {
    match communication {
        CommunicationMode::Talk => build_eval_response_format_config(),
        CommunicationMode::Silent => build_eval_silent_response_format_config(),
    }
}

fn seat_backend_and_model(seat: &SeatSpec) -> (&'static str, String) {
    match &seat.backend {
        SeatBackend::Local(l) => ("local", l.model.clone()),
        SeatBackend::Openrouter(o) => ("openrouter", o.model.clone()),
        SeatBackend::File { model } => (
            "file",
            model.clone().unwrap_or_else(|| "ClubBot".to_owned()),
        ),
    }
}

fn find_report<'a>(summary: &'a TurnSummary, guild: &str) -> Option<&'a SeatOutcome> {
    summary
        .reports
        .iter()
        .find(|r| r.guild.eq_ignore_ascii_case(guild))
        .map(|r| &r.outcome)
}

fn short_digest_prefix(digest: &str) -> String {
    let mut chars = digest.chars();
    let prefix: String = chars.by_ref().take(12).collect();
    if prefix.is_empty() {
        "<empty>".to_owned()
    } else if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn opt_digest_summary(digest: Option<&str>) -> String {
    match digest {
        Some(d) => short_digest_prefix(d),
        None => "none".to_owned(),
    }
}

const PREFLIGHT_RAW_TOOL_CALL_ID: &str = "call_preflight_1";

#[derive(Serialize)]
struct PreflightToolCallFunction<'a> {
    name: &'a str,
    arguments: &'a str,
}

#[derive(Serialize)]
struct PreflightToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: PreflightToolCallFunction<'a>,
}

#[derive(Serialize)]
struct PreflightChatMessage<'a> {
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<&'a [PreflightToolCall<'a>]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

#[derive(Serialize)]
struct PreflightApplyTemplateRequest<'a> {
    messages: &'a [PreflightChatMessage<'a>],
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_token_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_budget_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<&'a BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_reasoning: Option<bool>,
    tools: &'a [serde_json::Value],
}

fn derive_apply_template_url_for_local(local: &LocalSeat) -> Result<String, EvalError> {
    if let Some(origin) = local.tokenize_url.strip_suffix("/tokenize") {
        return Ok(format!("{origin}/apply-template"));
    }
    if let Some(origin) = local
        .endpoint_url
        .strip_suffix("/v1/chat/completions")
        .or_else(|| local.endpoint_url.strip_suffix("/chat/completions"))
    {
        return Ok(format!("{origin}/apply-template"));
    }
    Err(EvalError::PromptTemplateFailed(
        "PROMPT_TEMPLATE_FAILED: cannot derive /apply-template URL for local seat".to_owned(),
    ))
}

fn local_reasoning_budget_key_str(key: LocalReasoningBudgetKey) -> &'static str {
    match key {
        LocalReasoningBudgetKey::ThinkingTokenBudget => "thinking_token_budget",
        LocalReasoningBudgetKey::ReasoningBudgetTokens => "reasoning_budget_tokens",
    }
}

fn resolve_preflight_budget_fields(
    effective_reasoning_key: &str,
    budget: Option<u32>,
) -> (Option<u32>, Option<u32>, Option<(&str, u32)>) {
    match effective_reasoning_key {
        "thinking_token_budget" => (budget, None, None),
        "reasoning_budget_tokens" => (None, budget, None),
        custom_key => (None, None, budget.map(|b| (custom_key, b))),
    }
}

fn encode_preflight_request_body(
    req: &PreflightApplyTemplateRequest<'_>,
    custom_budget: Option<(&str, u32)>,
    context: &str,
) -> Result<String, EvalError> {
    let Some((key, val)) = custom_budget else {
        return serde_json::to_string(req)
            .map_err(|e| EvalError::SchemaValidation(format!("{context}: {e}")));
    };
    let mut obj = serde_json::to_value(req)
        .map_err(|e| EvalError::SchemaValidation(format!("{context}: {e}")))?;
    if let Some(map) = obj.as_object_mut() {
        map.insert(key.to_owned(), serde_json::Value::from(val));
    }
    serde_json::to_string(&obj).map_err(|e| EvalError::SchemaValidation(format!("{context}: {e}")))
}

#[allow(clippy::too_many_arguments)]
fn probe_local_tool_template(
    guild: &str,
    local: &LocalSeat,
    arm: EvalArm,
    communication: CommunicationMode,
    local_budget_key: LocalReasoningBudgetKey,
    transport: &dyn Transport,
    redaction_keys: &[ApiKey],
) -> Result<(), EvalError> {
    let tool_def = match (arm, communication) {
        (EvalArm::Control, CommunicationMode::Talk) => {
            build_discriminated_control_turn_orders_tool_definition()
        }
        (EvalArm::Control, CommunicationMode::Silent) => {
            build_discriminated_silent_control_turn_orders_tool_definition()
        }
        (EvalArm::On, CommunicationMode::Talk) => {
            build_discriminated_preview_turn_orders_tool_definition()
        }
        (EvalArm::On, CommunicationMode::Silent) => {
            build_discriminated_silent_preview_turn_orders_tool_definition()
        }
        (EvalArm::Off, _) => return Ok(()),
    };
    let tool_name = tool_def["function"]["name"].as_str().ok_or_else(|| {
        EvalError::SchemaValidation("generated tool definition missing function.name".to_owned())
    })?;
    let tpl_url = derive_apply_template_url_for_local(local)?;

    let (local_effort, local_budget, local_kwargs, local_include_reasoning) = match &local.reasoning
    {
        Some(r) => (
            r.effort.map(ReasoningEffort::as_str),
            r.budget_tokens,
            r.chat_template_kwargs.as_ref(),
            Some(!r.exclude_from_transcript),
        ),
        None => (None, None, None, None),
    };
    let default_reasoning_key = local_reasoning_budget_key_str(local_budget_key);
    let effective_reasoning_key = local
        .reasoning
        .as_ref()
        .and_then(|r| r.local_reasoning_budget_key.as_deref())
        .unwrap_or(default_reasoning_key);
    let (thinking_token_budget, reasoning_budget_tokens, custom_budget) =
        resolve_preflight_budget_fields(effective_reasoning_key, local_budget);

    let tools_slice = std::slice::from_ref(&tool_def);
    let init_msgs = [
        PreflightChatMessage {
            role: "system",
            content: Some("Evaluation startup tool-template preflight."),
            tool_calls: None,
            tool_call_id: None,
        },
        PreflightChatMessage {
            role: "user",
            content: Some("Verify initial tool-enabled prompt template compilation."),
            tool_calls: None,
            tool_call_id: None,
        },
    ];
    let init_req = PreflightApplyTemplateRequest {
        messages: &init_msgs,
        reasoning_effort: local_effort,
        thinking_token_budget,
        reasoning_budget_tokens,
        chat_template_kwargs: local_kwargs,
        include_reasoning: local_include_reasoning,
        tools: tools_slice,
    };
    let init_body = encode_preflight_request_body(
        &init_req,
        custom_budget,
        "encode initial tool-template preflight body",
    )?;
    let init_rendered = transport
        .apply_template(&tpl_url, &init_body, local.timeout)
        .map_err(|e| {
            let safe = redact_secrets_multi_with_limit(
                &e.to_string(),
                redaction_keys,
                MAX_REDACTION_SCAN_BYTES,
            );
            EvalError::PromptTemplateFailed(format!(
                "PROMPT_TEMPLATE_FAILED: startup tool-template preflight rejected initial tools schema for seat '{guild}' arm '{}' ({}): {safe}",
                arm.as_str(),
                communication.as_str()
            ))
        })?;
    if init_rendered.trim().is_empty() {
        return Err(EvalError::PromptTemplateFailed(format!(
            "PROMPT_TEMPLATE_FAILED: startup tool-template preflight returned empty prompt for seat '{guild}' arm '{}' ({})",
            arm.as_str(),
            communication.as_str()
        )));
    }

    let effective_requires_9char = match local.tool_call_id_format {
        ToolCallIdFormat::Auto => {
            league_relay::model_requires_9char_alnum_tool_call_id(&local.model)
        }
        ToolCallIdFormat::Alnum9 => true,
        ToolCallIdFormat::Verbatim => false,
    };
    let probe_tool_call_id = if effective_requires_9char {
        league_relay::normalize_local_wire_tool_call_id(PREFLIGHT_RAW_TOOL_CALL_ID)
    } else {
        PREFLIGHT_RAW_TOOL_CALL_ID.to_owned()
    };
    let encode_multi_turn_body = |call_id: &str| -> Result<String, EvalError> {
        let synthetic_calls = [PreflightToolCall {
            id: call_id,
            kind: "function",
            function: PreflightToolCallFunction {
                name: tool_name,
                arguments: "{\"market_actions\":[],\"bundle\":{}}",
            },
        }];
        let multi_msgs = [
            PreflightChatMessage {
                role: "system",
                content: Some("Evaluation startup tool-template preflight."),
                tool_calls: None,
                tool_call_id: None,
            },
            PreflightChatMessage {
                role: "user",
                content: Some("Verify multi-turn tool-call and tool-result template compilation."),
                tool_calls: None,
                tool_call_id: None,
            },
            PreflightChatMessage {
                role: "assistant",
                content: Some(""),
                tool_calls: Some(&synthetic_calls),
                tool_call_id: None,
            },
            PreflightChatMessage {
                role: "tool",
                content: Some("{\"status\":\"ok\"}"),
                tool_calls: None,
                tool_call_id: Some(call_id),
            },
        ];
        let multi_req = PreflightApplyTemplateRequest {
            messages: &multi_msgs,
            reasoning_effort: local_effort,
            thinking_token_budget,
            reasoning_budget_tokens,
            chat_template_kwargs: local_kwargs,
            include_reasoning: local_include_reasoning,
            tools: tools_slice,
        };
        encode_preflight_request_body(
            &multi_req,
            custom_budget,
            "encode multi-turn tool-template preflight body",
        )
    };
    let multi_body = encode_multi_turn_body(&probe_tool_call_id)?;
    let multi_rendered = match transport.apply_template(&tpl_url, &multi_body, local.timeout) {
        Ok(rendered) => rendered,
        Err(e) => {
            let safe = redact_secrets_multi_with_limit(
                &e.to_string(),
                redaction_keys,
                MAX_REDACTION_SCAN_BYTES,
            );
            let mut hint = String::new();
            if !effective_requires_9char {
                let norm_id =
                    league_relay::normalize_local_wire_tool_call_id(PREFLIGHT_RAW_TOOL_CALL_ID);
                if let Ok(diag_body) = encode_multi_turn_body(&norm_id)
                    && let Ok(diag_rendered) =
                        transport.apply_template(&tpl_url, &diag_body, local.timeout)
                    && !diag_rendered.trim().is_empty()
                {
                    hint = match local.tool_call_id_format {
                        ToolCallIdFormat::Auto => format!(
                            "; remediation hint: secondary probe with 9-char alphanumeric tool_call_id '{}' succeeded, indicating the local server Jinja template enforces 9-char alphanumeric tool_call_ids while model '{}' did not match league_relay::model_requires_9char_alnum_tool_call_id (configure \"tool_call_id_format\": \"9char_alnum\" in seats.json or use a recognized model slug)",
                            norm_id, local.model
                        ),
                        ToolCallIdFormat::Verbatim => format!(
                            "; remediation hint: secondary probe with 9-char alphanumeric tool_call_id '{}' succeeded, indicating the local server Jinja template enforces 9-char alphanumeric tool_call_ids while seat '{guild}' pins \"tool_call_id_format\": \"verbatim\" (switch \"tool_call_id_format\" to \"9char_alnum\" or \"auto\" in seats.json)",
                            norm_id
                        ),
                        ToolCallIdFormat::Alnum9 => String::new(),
                    };
                }
            }
            return Err(EvalError::PromptTemplateFailed(format!(
                "PROMPT_TEMPLATE_FAILED: startup multi-turn tool-call/tool-result preflight rejected tool_call_id '{}' for seat '{guild}' arm '{}' ({}): {safe}{hint}",
                probe_tool_call_id,
                arm.as_str(),
                communication.as_str()
            )));
        }
    };
    if multi_rendered.trim().is_empty() {
        return Err(EvalError::PromptTemplateFailed(format!(
            "PROMPT_TEMPLATE_FAILED: startup multi-turn tool-template preflight returned empty prompt for seat '{guild}' arm '{}' ({})",
            arm.as_str(),
            communication.as_str()
        )));
    }
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct PreflightProbeKey {
    tokenize_url: String,
    endpoint_url: String,
    model: String,
    reasoning_key: String,
    arm: &'static str,
    tool_call_id_format: &'static str,
    effective_reasoning_key: String,
    tool_round_max_output_tokens: Option<u32>,
    schema_commit_max_output_tokens: Option<u32>,
}

fn preflight_local_tool_templates_for_seats(
    seats: &[SeatSpec],
    seat_indices: &BTreeSet<usize>,
    arms: &[EvalArm],
    communication: CommunicationMode,
    serving_record: Option<&ServingManifestRecord>,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
) -> Result<(), EvalError> {
    let redaction_keys: Vec<ApiKey> = redaction_key.cloned().into_iter().collect();
    let local_budget_key = local_reasoning_budget_key_for_manifest(serving_record);
    let default_reasoning_key = local_reasoning_budget_key_str(local_budget_key);
    let mut seen_probes: BTreeSet<PreflightProbeKey> = BTreeSet::new();

    for &idx in seat_indices {
        let Some(seat) = seats.get(idx) else {
            continue;
        };
        let SeatBackend::Local(local) = &seat.backend else {
            continue;
        };
        let reasoning_key = serde_json::to_string(&local.reasoning).map_err(|e| {
            EvalError::SchemaValidation(format!("encode local reasoning config key: {e}"))
        })?;
        let effective_reasoning_key = local
            .reasoning
            .as_ref()
            .and_then(|r| r.local_reasoning_budget_key.as_deref())
            .unwrap_or(default_reasoning_key);
        for &arm in arms {
            if !matches!(arm, EvalArm::Control | EvalArm::On) {
                continue;
            }
            if !seen_probes.insert(PreflightProbeKey {
                tokenize_url: local.tokenize_url.clone(),
                endpoint_url: local.endpoint_url.clone(),
                model: local.model.clone(),
                reasoning_key: reasoning_key.clone(),
                arm: arm.as_str(),
                tool_call_id_format: local.tool_call_id_format.as_str(),
                effective_reasoning_key: effective_reasoning_key.to_owned(),
                tool_round_max_output_tokens: local.tool_round_max_output_tokens,
                schema_commit_max_output_tokens: local.schema_commit_max_output_tokens,
            }) {
                continue;
            }
            probe_local_tool_template(
                &seat.guild,
                local,
                arm,
                communication,
                local_budget_key,
                transport,
                &redaction_keys,
            )?;
        }
    }
    Ok(())
}

/// Run an Evaluation Mode game cleanly using `transport` (`off` or `on`; offline `NoopTransport` or
/// mock HTTP `Transport` in tests, real HTTP `Transport` in live runs).
pub fn run_play_with_transport(
    opts: &PlayOptions,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
) -> Result<EvalManifest, EvalError> {
    run_play_with_transport_and_git_sha(opts, transport, redaction_key, &CrateGitShaSource::Live)
}

/// Testable entry point for [`run_play_with_transport`] allowing callers to supply a
/// [`CrateGitShaSource`] seam instead of inspecting the live working tree.
pub fn run_play_with_transport_and_git_sha(
    opts: &PlayOptions,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
    git_sha: &CrateGitShaSource<'_>,
) -> Result<EvalManifest, EvalError> {
    run_play_with_communication_and_git_sha(
        opts,
        CommunicationMode::Talk,
        transport,
        redaction_key,
        git_sha,
    )
}

/// Run an Evaluation Mode game under `communication` (`talk` or `silent`) using `transport`
/// and a caller-supplied [`CrateGitShaSource`].
pub fn run_play_with_communication_and_git_sha(
    opts: &PlayOptions,
    communication: CommunicationMode,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
    git_sha: &CrateGitShaSource<'_>,
) -> Result<EvalManifest, EvalError> {
    if opts.turns == 0 || opts.turns > HARD_TURN_CAP {
        return Err(EvalError::Usage(format!(
            "--turns must be in 1..={HARD_TURN_CAP}, got {}",
            opts.turns
        )));
    }
    let preview_mode = arm_to_preview_mode(opts.arm)?;
    let (wrapper_version, wrapper_sha256) = validate_wrapper_and_extract(
        &opts.wrapper_path,
        opts.wrapper_version.as_deref(),
        communication,
    )?;
    let seats_sha256 = hash_file_sha256(&opts.seats_path, "seats file")?;
    let mem_mode = memory_mode_str(opts.memory_mode).to_owned();
    let seats_file =
        SeatFile::load_with_allowed_hosts(&opts.seats_path, redaction_key, &opts.allowed_vm_hosts)?;
    validate_eval_seats_for_communication(&seats_file, communication)?;

    let (model_seats, suppress_regent_seats) = seat_suppresses_regent_flags(&seats_file)?;
    let has_model_seat = model_seats.iter().any(|&is_model| is_model);
    let crate_git_sha = resolve_crate_git_sha_from(git_sha)?;
    let serving_record =
        resolve_serving_manifest_opt(opts.serving_manifest_path.as_deref(), has_model_seat)?;
    validate_eval_reasoning_budgets(&seats_file, serving_record.as_ref())?;
    let serving_manifest_sha256 = serving_record
        .as_ref()
        .map(|rec| {
            serde_json::to_vec(rec)
                .map(|bytes| sha256_hex(&bytes))
                .map_err(|e| EvalError::Io(format!("encode serving manifest digest: {e}")))
        })
        .transpose()?;
    let serving_env_snapshot = capture_serving_env_snapshot()?;

    let response_format = build_eval_response_format_for(communication)?;
    let response_schema_sha256 = response_format.canonical_sha256();
    let tool_schema_sha256 = silent_tool_schema_sha256(communication, opts.arm);
    let eval_reply_wording_arm = eval_reply_wording_arm_for(communication);
    let relay_wording_arm = preview_mode.wording_arm().to_owned();

    let setup_path = opts.game_dir.join("setup.json");
    let manifest_path = opts.game_dir.join("manifest.json");

    let (mut host, needs_persist) = if setup_path.exists() {
        let raw_setup = fs::read_to_string(&setup_path)
            .map_err(|e| EvalError::Io(format!("read {}: {e}", setup_path.display())))?;
        let existing_setup: EvalSetupFile = serde_json::from_str(&raw_setup)
            .map_err(|e| EvalError::Io(format!("parse {}: {e}", setup_path.display())))?;
        let mut host = EvalHost::read_game_save_and_seal(&opts.game_dir, TableId(opts.table_id))?;
        if existing_setup.game_id != host.game_id() {
            return Err(EvalError::IncompatibleEvalSetup(format!(
                "setup.json game_id '{}' does not match seal game_id '{}'",
                existing_setup.game_id,
                host.game_id()
            )));
        }
        let mut mismatches = Vec::new();
        if existing_setup.communication != communication {
            mismatches.push(format!(
                "--communication (setup='{}', requested='{}')",
                existing_setup.communication.as_str(),
                communication.as_str()
            ));
        }
        if existing_setup.arm != opts.arm {
            mismatches.push(format!(
                "--arm (setup='{}', requested='{}')",
                existing_setup.arm.as_str(),
                opts.arm.as_str()
            ));
        }
        if existing_setup.table_id != opts.table_id {
            mismatches.push(format!(
                "--table-id (setup={}, requested={})",
                existing_setup.table_id, opts.table_id
            ));
        }
        if existing_setup.seed != opts.seed {
            mismatches.push(format!(
                "--seed (setup={}, requested={})",
                existing_setup.seed, opts.seed
            ));
        }
        if existing_setup.wrapper_sha256 != wrapper_sha256 {
            mismatches.push(format!(
                "--wrapper wrapper_sha256 (setup={}, requested={})",
                short_digest_prefix(&existing_setup.wrapper_sha256),
                short_digest_prefix(&wrapper_sha256)
            ));
        }
        if existing_setup.memory_mode != mem_mode {
            mismatches.push(format!(
                "--memory-mode (setup='{}', requested='{}')",
                existing_setup.memory_mode, mem_mode
            ));
        }
        if existing_setup.seats_sha256 != seats_sha256 {
            mismatches.push(format!(
                "--seats seats_sha256 (setup={}, requested={})",
                short_digest_prefix(&existing_setup.seats_sha256),
                short_digest_prefix(&seats_sha256)
            ));
        }
        if existing_setup.tool_schema_sha256 != tool_schema_sha256 {
            mismatches.push(format!(
                "tool_schema_sha256 (setup={}, requested={})",
                opt_digest_summary(existing_setup.tool_schema_sha256.as_deref()),
                opt_digest_summary(tool_schema_sha256.as_deref())
            ));
        }
        if existing_setup.serving_manifest_sha256 != serving_manifest_sha256 {
            mismatches.push(format!(
                "--serving-manifest serving_manifest_sha256 (setup={}, requested={})",
                opt_digest_summary(existing_setup.serving_manifest_sha256.as_deref()),
                opt_digest_summary(serving_manifest_sha256.as_deref())
            ));
        }
        if !mismatches.is_empty() {
            return Err(EvalError::IncompatibleEvalSetup(format!(
                "cannot resume game_dir {} with mismatched setup field(s): {}",
                opts.game_dir.display(),
                mismatches.join("; ")
            )));
        }
        host.set_engine_commit(&crate_git_sha)?;
        (host, false)
    } else if dir_has_eval_save_or_seal(&opts.game_dir)? {
        let mut host =
            EvalHost::fork_duplicate_from_game_dir(&opts.game_dir, TableId(opts.table_id))?;
        host.set_engine_commit(&crate_git_sha)?;
        (host, true)
    } else {
        let bot_tie_seed = draw_os_bot_tie_seed()?;
        let mut host = EvalHost::from_standard_setup_with_model_seats(
            TableId(opts.table_id),
            4,
            opts.seed,
            bot_tie_seed,
            &suppress_regent_seats,
        )?;
        host.set_engine_commit(&crate_git_sha)?;
        (host, true)
    };

    let (has_regents, seat_regents) = seat_regent_flags(&host, &seats_file);
    ensure_no_model_seat_regent_at_startup(
        &host,
        &suppress_regent_seats,
        &has_regents,
        &seats_file,
    )?;

    let all_seat_indices: BTreeSet<usize> = (0..seats_file.seats.len()).collect();
    preflight_local_tool_templates_for_seats(
        &seats_file.seats,
        &all_seat_indices,
        &[opts.arm],
        communication,
        serving_record.as_ref(),
        transport,
        redaction_key,
    )?;

    fs::create_dir_all(&opts.game_dir)
        .map_err(|e| EvalError::Io(format!("create game_dir {}: {e}", opts.game_dir.display())))?;
    if needs_persist {
        persist_eval_game_state(&host, &opts.game_dir)?;
    }

    let setup_record = EvalSetupFile {
        game_id: host.game_id().to_owned(),
        table_id: opts.table_id,
        seed: opts.seed,
        turns: opts.turns,
        seat_count: 4,
        communication,
        arm: opts.arm,
        eval_reply_wording_arm: eval_reply_wording_arm.to_owned(),
        relay_wording_arm: relay_wording_arm.clone(),
        wrapper_version: wrapper_version.clone(),
        wrapper_sha256: wrapper_sha256.clone(),
        memory_mode: mem_mode,
        seats_sha256,
        response_schema_sha256: Some(response_schema_sha256.clone()),
        tool_schema_sha256,
        serving_manifest_sha256,
    };
    write_json_pretty_atomic(&setup_path, &setup_record)?;

    let to_seat_dir = opts.game_dir.join("to-seat");
    let decisions_dir = opts.game_dir.join("decisions");
    let receipts_dir = opts.game_dir.join("receipts");
    let checkpoints_dir = opts.game_dir.join("checkpoints");
    let calls_path = opts.game_dir.join("relay").join("calls.jsonl");

    let mut played_turns = u8::try_from(host.public_receipts().len()).unwrap_or(u8::MAX);
    let (mut refusal_by_seat, mut refusal_by_arm, mut wrong_part_refusals) = if played_turns > 0 {
        let recounted = recount_manifest_counters_from_decisions(
            &decisions_dir,
            played_turns,
            &seats_file,
            opts.arm,
            communication,
        )?;
        (recounted.by_seat, recounted.by_arm, recounted.wrong_part)
    } else {
        let (by_seat, by_arm) = init_refusal_maps(&seats_file, opts.arm);
        (by_seat, by_arm, WrongPartCounter::default())
    };

    let seated_guilds: Vec<String> = seats_file.seats.iter().map(|s| s.guild.clone()).collect();
    let bot = ClubBot::new(host.bot_tie_seed());

    while played_turns < opts.turns && host.phase() == TurnPhase::TalkAndMarket {
        let day = host.turn();
        ensure_no_partial_from_seat_for_day(&opts.game_dir, day)?;
        let day_str = format!("{day:02}");
        let eval_budget_key = local_reasoning_budget_key_for_manifest(serving_record.as_ref());

        // --- TALK ROUND (omitted completely under `silent`) ---
        let talk_observations = if communication == CommunicationMode::Talk {
            let mut whispers_by_guild: BTreeMap<String, Vec<UntrustedWhisper>> = BTreeMap::new();
            for g in &seated_guilds {
                whispers_by_guild.insert(g.clone(), Vec::new());
            }

            let mut talk_obs_vec = Vec::with_capacity(4);
            for (idx, seat) in seats_file.seats.iter().enumerate() {
                let obs = host.observe_seat(Seat(idx as u8))?;
                let prompt_md =
                    render_seat_view_markdown_for_communication(Round::Talk, communication, &obs)?;
                write_text_atomic(
                    &to_seat_dir.join(format!("day-{day_str}-talk-{}.md", seat.guild)),
                    &prompt_md,
                )?;
                talk_obs_vec.push(obs);
            }

            let talk_cfg = TurnConfig::new(
                opts.game_dir.clone(),
                day_str.clone(),
                Round::Talk,
                seats_file.clone(),
                Some(opts.wrapper_path.clone()),
                opts.live,
                opts.cap_credits,
            )
            .with_cap_gpu_secs(opts.cap_gpu_secs)
            .with_memory_mode(opts.memory_mode)
            .with_response_format(Some(response_format.clone()))
            .with_preview_tool(preview_mode)
            .with_eval_mode(true)
            .with_schema_profile(SchemaProfile::Discriminated)
            .with_local_reasoning_budget_key(eval_budget_key)
            .with_allowed_vm_hosts(opts.allowed_vm_hosts.clone());

            let talk_calls_offset = count_calls_lines(&calls_path)?;
            let talk_summary = run_turn(&talk_cfg, transport, redaction_key)?;
            check_turn_summary_prompt_telemetry(&talk_summary)?;
            for (idx, seat) in seats_file.seats.iter().enumerate() {
                let keeps_notes = seat_keeps_notes(seat, &seats_file, opts.memory_mode);
                let record = match &seat.backend {
                    SeatBackend::File { model } => {
                        let policy =
                            EvalFileSeatModel::parse_for_seat(&seat.guild, model.as_deref())?;
                        if policy == EvalFileSeatModel::ClubBot {
                            empty_clubbot_decision(
                                communication,
                                host.game_id(),
                                opts.table_id,
                                day,
                                Round::Talk,
                                idx as u8,
                                &seat.guild,
                                opts.arm,
                                BTreeMap::new(),
                                None,
                            )
                        } else {
                            let (_msgs, accepted_whispers, raw_reply) =
                                decide_scripted_baseline_talk(
                                    policy,
                                    &talk_obs_vec[idx],
                                    &seated_guilds,
                                )?;
                            for (recipient_guild, whisper) in accepted_whispers {
                                if let Some(bucket) = whispers_by_guild.get_mut(&recipient_guild) {
                                    bucket.push(whisper);
                                }
                            }
                            scripted_baseline_decision(
                                communication,
                                host.game_id(),
                                opts.table_id,
                                day,
                                Round::Talk,
                                idx as u8,
                                &seat.guild,
                                opts.arm,
                                policy,
                                raw_reply,
                                BTreeMap::new(),
                                None,
                            )
                        }
                    }
                    SeatBackend::Local(_) | SeatBackend::Openrouter(_) => {
                        let diag = read_round_attempt_diagnostics(
                            &opts.game_dir,
                            &calls_path,
                            talk_calls_offset,
                            &day_str,
                            Round::Talk,
                            idx as u8,
                            &seat.guild,
                            communication,
                        )?;
                        resolve_talk_model_round(
                            host.game_id(),
                            opts.table_id,
                            day,
                            idx as u8,
                            &seat.guild,
                            opts.arm,
                            keeps_notes,
                            &seated_guilds,
                            find_report(&talk_summary, &seat.guild),
                            diag,
                            &mut whispers_by_guild,
                            &mut refusal_by_seat,
                            &mut refusal_by_arm,
                            &mut wrong_part_refusals,
                        )?
                    }
                };
                write_json_pretty_atomic(
                    &decisions_dir.join(format!("day-{day_str}-talk-{}.json", seat.guild)),
                    &record,
                )?;
            }

            // Write `negotiation.json` for ALL 4 seats (`1.5`: every seat sees `eval_batna` on `act`).
            for seat in &seats_file.seats {
                let whispers = whispers_by_guild.remove(&seat.guild).unwrap_or_default();
                let neg = build_act_negotiation_inputs(whispers);
                write_json_pretty_atomic(
                    &to_seat_dir.join(format!("day-{day_str}-act-{}.negotiation.json", seat.guild)),
                    &neg,
                )?;
            }
            Some(talk_obs_vec)
        } else {
            None
        };

        // --- PRE-ACT CHECKPOINT (`R9`: BEFORE act prompt or reply collection) ---
        host.write_pre_act_checkpoint(&checkpoints_dir)?;
        snapshot_pre_act_scratchpads(
            &opts.game_dir,
            &checkpoints_dir,
            day,
            &seats_file,
            opts.memory_mode,
        )?;

        // --- ACT ROUND ---
        let mut seat_observations = Vec::with_capacity(4);
        for (idx, seat) in seats_file.seats.iter().enumerate() {
            let obs = host.observe_seat(Seat(idx as u8))?;
            let act_md =
                render_seat_view_markdown_for_communication(Round::Act, communication, &obs)?;
            write_text_atomic(
                &to_seat_dir.join(format!("day-{day_str}-act-{}.md", seat.guild)),
                &act_md,
            )?;
            if matches!(opts.arm, EvalArm::On | EvalArm::Control)
                && !matches!(seat.backend, SeatBackend::File { .. })
            {
                let preview_json = render_preview_state_json(&obs)?;
                write_text_atomic(
                    &to_seat_dir.join(format!(
                        "day-{day_str}-act-{}.preview-state.json",
                        seat.guild
                    )),
                    &preview_json,
                )?;
            }
            seat_observations.push(obs);
        }

        let act_cfg = TurnConfig::new(
            opts.game_dir.clone(),
            day_str.clone(),
            Round::Act,
            seats_file.clone(),
            Some(opts.wrapper_path.clone()),
            opts.live,
            opts.cap_credits,
        )
        .with_cap_gpu_secs(opts.cap_gpu_secs)
        .with_memory_mode(opts.memory_mode)
        .with_response_format(Some(response_format.clone()))
        .with_preview_tool(preview_mode)
        .with_eval_mode(true)
        .with_schema_profile(SchemaProfile::Discriminated)
        .with_silent_market(communication == CommunicationMode::Silent)
        .with_local_reasoning_budget_key(eval_budget_key)
        .with_allowed_vm_hosts(opts.allowed_vm_hosts.clone());

        let act_calls_offset = count_calls_lines(&calls_path)?;
        let act_summary = run_turn(&act_cfg, transport, redaction_key)?;
        check_turn_summary_prompt_telemetry(&act_summary)?;

        let mut submissions: BTreeMap<u8, EvalActSubmission> = BTreeMap::new();
        let mut baselines: Vec<EvalActSubmission> = Vec::with_capacity(4);
        let mut pending_act_records: Vec<EvalDecisionRecord> = Vec::with_capacity(4);

        for (idx, seat) in seats_file.seats.iter().enumerate() {
            let own_mandate = host.mandate_for_seat(Seat(idx as u8))?;
            let bot_dec = bot.decide_full_turn(&seat_observations[idx], own_mandate);
            let bot_sub = EvalActSubmission {
                market_actions: bot_dec.pass_a_actions,
                pass_b_actions: bot_dec.pass_b_actions,
                bundle: bot_dec.bundle,
            };
            baselines.push(bot_sub.clone());

            let keeps_notes = seat_keeps_notes(seat, &seats_file, opts.memory_mode);
            let (submission, record) = match &seat.backend {
                SeatBackend::File { model } => {
                    let policy = EvalFileSeatModel::parse_for_seat(&seat.guild, model.as_deref())?;
                    if policy == EvalFileSeatModel::ClubBot {
                        let rec = empty_clubbot_decision(
                            communication,
                            host.game_id(),
                            opts.table_id,
                            day,
                            Round::Act,
                            idx as u8,
                            &seat.guild,
                            opts.arm,
                            BTreeMap::new(),
                            Some(bot_sub.clone()),
                        );
                        (bot_sub, rec)
                    } else {
                        let (sub, raw_reply) = decide_scripted_baseline_act(
                            policy,
                            communication,
                            opts.seed,
                            &seat_observations[idx],
                            own_mandate,
                            &seated_guilds,
                            Some(&to_seat_dir),
                            talk_observations.as_ref().and_then(|v| v.get(idx)),
                        )?;
                        let rec = scripted_baseline_decision(
                            communication,
                            host.game_id(),
                            opts.table_id,
                            day,
                            Round::Act,
                            idx as u8,
                            &seat.guild,
                            opts.arm,
                            policy,
                            raw_reply,
                            BTreeMap::new(),
                            Some(bot_sub),
                        );
                        (sub, rec)
                    }
                }
                SeatBackend::Local(_) | SeatBackend::Openrouter(_) => {
                    let diag = read_round_attempt_diagnostics(
                        &opts.game_dir,
                        &calls_path,
                        act_calls_offset,
                        &day_str,
                        Round::Act,
                        idx as u8,
                        &seat.guild,
                        communication,
                    )?;
                    resolve_act_model_round(
                        communication,
                        host.game_id(),
                        opts.table_id,
                        day,
                        idx as u8,
                        &seat.guild,
                        opts.arm,
                        keeps_notes,
                        find_report(&act_summary, &seat.guild),
                        diag,
                        BTreeMap::new(),
                        bot_sub,
                        Some(&mut refusal_by_seat),
                        Some(&mut refusal_by_arm),
                        Some(&mut wrong_part_refusals),
                    )?
                }
            };
            submissions.insert(idx as u8, submission);
            pending_act_records.push(record);
        }

        let apply_outcome = host.apply_act_submissions(&submissions)?;
        host.write_act_recorded_seal(&checkpoints_dir)?;

        for mut rec in pending_act_records {
            let seat_idx = rec.seat;
            if let Some(report) = apply_outcome.seats.get(&seat_idx) {
                populate_act_apply_telemetry(
                    &mut rec,
                    &submissions[&seat_idx],
                    report,
                    opts.arm,
                    Some(&mut refusal_by_seat),
                    Some(&mut refusal_by_arm),
                )?;
            }
            write_json_pretty_atomic(
                &decisions_dir.join(format!("day-{day_str}-act-{}.json", rec.guild)),
                &rec,
            )?;
        }

        let receipt = host.sweep_turn()?;
        write_json_pretty_atomic(
            &receipts_dir.join(format!("day-{day_str}.receipt.json")),
            &receipt,
        )?;
        persist_eval_game_state(&host, &opts.game_dir)?;
        played_turns = u8::try_from(host.public_receipts().len()).unwrap_or(u8::MAX);

        let regent_hit = find_model_seat_regent_intervention(&receipt, &model_seats, &seats_file);
        let turn_regent_audit = build_turn_regent_audit(host.public_receipts());
        let voided = regent_hit.is_some();
        let void_error_code = regent_hit
            .as_ref()
            .map(|_| "MODEL_SEAT_REGENT_INTERVENTION".to_owned());
        let voided_games_by_arm =
            BTreeMap::from([(opts.arm.as_str().to_owned(), u64::from(voided))]);

        // Write `manifest.json` after every completed turn so counts and Regent audit stay current on disk.
        wrong_part_refusals.validate_rates()?;
        let turn_manifest = build_eval_manifest(
            communication,
            host.game_id(),
            opts.table_id,
            opts.seed,
            opts.arm,
            eval_reply_wording_arm,
            &relay_wording_arm,
            &wrapper_version,
            &wrapper_sha256,
            &response_schema_sha256,
            &crate_git_sha,
            played_turns,
            &seats_file,
            opts.memory_mode,
            &has_regents,
            seat_regents.clone(),
            turn_regent_audit,
            voided,
            void_error_code,
            voided_games_by_arm,
            serving_record.clone(),
            serving_env_snapshot.clone(),
            &refusal_by_seat,
            &refusal_by_arm,
            &wrong_part_refusals,
        );
        write_json_pretty_atomic(&manifest_path, &turn_manifest)?;
        if let Some(msg) = regent_hit {
            return Err(EvalError::ModelSeatRegentIntervention(msg));
        }
    }

    if host.phase() == TurnPhase::AwaitingMandateReveal {
        let (scoreboard, replay_log, _predicates, metrics) = host.finalize_eval_season()?;
        let replayed: ReplayOutcome = replay_eval_season(&replay_log)?;
        if replayed.scoreboard != scoreboard {
            return Err(EvalError::Io(
                "replayed scoreboard diverged from live finalized scoreboard".to_owned(),
            ));
        }
        write_json_pretty_atomic(
            &opts
                .game_dir
                .join(format!("eval-{}.replay.json", opts.table_id)),
            &replay_log,
        )?;
        write_json_pretty_atomic(&opts.game_dir.join("scoreboard.json"), &scoreboard)?;
        write_json_pretty_atomic(&opts.game_dir.join("metrics.json"), &metrics)?;
        persist_eval_game_state(&host, &opts.game_dir)?;
    }

    let existing_regent_hit = host
        .public_receipts()
        .iter()
        .find_map(|r| find_model_seat_regent_intervention(r, &model_seats, &seats_file));
    let turn_regent_audit = build_turn_regent_audit(host.public_receipts());
    let voided = existing_regent_hit.is_some();
    let void_error_code = existing_regent_hit
        .as_ref()
        .map(|_| "MODEL_SEAT_REGENT_INTERVENTION".to_owned());
    let voided_games_by_arm = BTreeMap::from([(opts.arm.as_str().to_owned(), u64::from(voided))]);

    wrong_part_refusals.validate_rates()?;
    let manifest = build_eval_manifest(
        communication,
        host.game_id(),
        opts.table_id,
        opts.seed,
        opts.arm,
        eval_reply_wording_arm,
        &relay_wording_arm,
        &wrapper_version,
        &wrapper_sha256,
        &response_schema_sha256,
        &crate_git_sha,
        played_turns,
        &seats_file,
        opts.memory_mode,
        &has_regents,
        seat_regents,
        turn_regent_audit,
        voided,
        void_error_code,
        voided_games_by_arm,
        serving_record,
        serving_env_snapshot,
        &refusal_by_seat,
        &refusal_by_arm,
        &wrong_part_refusals,
    );
    write_json_pretty_atomic(&manifest_path, &manifest)?;
    if let Some(msg) = existing_regent_hit {
        return Err(EvalError::ModelSeatRegentIntervention(msg));
    }
    Ok(manifest)
}

fn snapshot_pre_act_scratchpads(
    game_dir: &Path,
    checkpoints_dir: &Path,
    day: u8,
    seats_file: &SeatFile,
    memory_mode: MemoryMode,
) -> Result<(), EvalError> {
    let relay_seats_dir = game_dir.join("relay").join("seats");
    for seat in &seats_file.seats {
        if !seat_keeps_notes(seat, seats_file, memory_mode) {
            continue;
        }
        let guild = &seat.guild;
        let src = relay_seats_dir.join(format!("{guild}.scratchpad.md"));
        let content = if src.exists() {
            fs::read_to_string(&src)
                .map_err(|e| EvalError::Io(format!("read scratchpad {}: {e}", src.display())))?
        } else {
            String::new()
        };
        let dst = checkpoints_dir.join(format!("day-{day:02}-pre-act.{guild}.scratchpad.md"));
        write_text_atomic(&dst, &content)?;
    }
    Ok(())
}

fn ensure_arm_dir_empty(arm_dir: &Path) -> Result<(), EvalError> {
    if !arm_dir.exists() {
        return Ok(());
    }
    let mut entries = fs::read_dir(arm_dir)
        .map_err(|e| EvalError::Io(format!("read branch arm dir {}: {e}", arm_dir.display())))?;
    if entries
        .next()
        .transpose()
        .map_err(|e| EvalError::Io(format!("scan branch arm dir {}: {e}", arm_dir.display())))?
        .is_some()
    {
        return Err(EvalError::BranchArmDirNotEmpty(format!(
            "branch output directory {} already exists and is non-empty",
            arm_dir.display()
        )));
    }
    Ok(())
}

/// Evaluate one or more frozen pre-act checkpoints across independent arms (`off`, `control`, `on`).
///
/// Writes only spectator/public artifacts under `opts.out_dir` (never `.seal` files or secret bytes).
pub fn run_branch_with_transport(
    opts: &BranchOptions,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
) -> Result<Vec<BranchArmOutcome>, EvalError> {
    run_branch_with_transport_and_git_sha(opts, transport, redaction_key, &CrateGitShaSource::Live)
}

/// Testable entry point for [`run_branch_with_transport`] allowing callers to supply a
/// [`CrateGitShaSource`] seam instead of inspecting the live working tree.
pub fn run_branch_with_transport_and_git_sha(
    opts: &BranchOptions,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
    git_sha: &CrateGitShaSource<'_>,
) -> Result<Vec<BranchArmOutcome>, EvalError> {
    run_branch_with_communication_and_git_sha(
        opts,
        CommunicationMode::Talk,
        transport,
        redaction_key,
        git_sha,
    )
}

/// Evaluate one or more frozen pre-act checkpoints under `communication` (`talk` or `silent`).
pub fn run_branch_with_communication_and_git_sha(
    opts: &BranchOptions,
    communication: CommunicationMode,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
    git_sha: &CrateGitShaSource<'_>,
) -> Result<Vec<BranchArmOutcome>, EvalError> {
    if opts.arms.is_empty() {
        return Err(EvalError::Usage(
            "branch requires at least one `--arm` / `--arms` entry".to_owned(),
        ));
    }
    let mut seen_arms = BTreeSet::new();
    for &arm in &opts.arms {
        if !seen_arms.insert(arm) {
            return Err(EvalError::Usage(format!(
                "duplicate branch arm `{}` in branch options",
                arm.as_str()
            )));
        }
    }
    let mut active_arms_joined = Vec::with_capacity(opts.arms.len());
    for &arm in &opts.arms {
        active_arms_joined.push(arm_to_preview_mode(arm)?.wording_arm());
    }
    let active_arms_str = active_arms_joined.join(",");

    let targets: Vec<(PathBuf, String, PathBuf)> = match (&opts.checkpoint_prefix, &opts.list_path)
    {
        (Some(prefix), None) => {
            let Some(ref focal) = opts.focal_seat else {
                return Err(EvalError::Usage(
                    "branch with `--checkpoint` requires `--seat <guild|0..3>`".to_owned(),
                ));
            };
            vec![(prefix.clone(), focal.clone(), opts.out_dir.clone())]
        }
        (None, Some(list_path)) => {
            let raw = fs::read_to_string(list_path).map_err(|e| {
                EvalError::CheckpointNotFound(format!(
                    "read selection list {}: {e}",
                    list_path.display()
                ))
            })?;
            let list: SelectionList = serde_json::from_str(&raw).map_err(|e| {
                EvalError::Io(format!("parse selection list {}: {e}", list_path.display()))
            })?;
            if list.states.is_empty() {
                return Err(EvalError::Usage(format!(
                    "selection list {} contains zero states",
                    list_path.display()
                )));
            }
            list.states
                .into_iter()
                .enumerate()
                .map(|(i, s)| {
                    let target_out = opts
                        .out_dir
                        .join(format!("item-{i:03}-day-{:02}-{}", s.day, s.seat_guild));
                    (
                        expand_home_path(&s.checkpoint_prefix),
                        s.seat_guild,
                        target_out,
                    )
                })
                .collect()
        }
        _ => {
            return Err(EvalError::Usage(
                "branch requires exactly one of `--checkpoint` or `--list`".to_owned(),
            ));
        }
    };

    // Enforce source/target communication agreement before wrapper hash checks so mismatches report
    // `COMMUNICATION_CONDITION_MISMATCH` naming both conditions regardless of which wrapper was passed.
    for (prefix, _, _) in &targets {
        if let Some(source_game_dir) = prefix.parent().and_then(|p| p.parent()) {
            let source_setup_path = source_game_dir.join("setup.json");
            if source_setup_path.exists() {
                let raw_setup = fs::read_to_string(&source_setup_path).map_err(|e| {
                    EvalError::Io(format!(
                        "read source setup {}: {e}",
                        source_setup_path.display()
                    ))
                })?;
                if let Ok(source_setup) = serde_json::from_str::<EvalSetupFile>(&raw_setup)
                    && source_setup.communication != communication
                {
                    return Err(EvalError::CommunicationConditionMismatch {
                        checkpoint_condition: source_setup.communication.as_str().to_owned(),
                        requested_condition: communication.as_str().to_owned(),
                    });
                }
            }
        }
    }

    let (wrapper_version, wrapper_sha256) =
        validate_wrapper_and_extract(&opts.wrapper_path, None, communication)?;
    let seats_sha256 = hash_file_sha256(&opts.seats_path, "seats file")?;
    let expected_memory_mode = memory_mode_str(opts.memory_mode);
    let seats_file =
        SeatFile::load_with_allowed_hosts(&opts.seats_path, redaction_key, &opts.allowed_vm_hosts)?;
    validate_eval_seats_for_communication(&seats_file, communication)?;
    let response_format = build_eval_response_format_for(communication)?;
    let response_schema_sha256 = response_format.canonical_sha256();

    let has_model_focal = targets.iter().try_fold(false, |acc, (_, focal_spec, _)| {
        let idx = resolve_focal_seat(&seats_file, focal_spec)?;
        Ok::<bool, EvalError>(
            acc || !matches!(seats_file.seats[idx].backend, SeatBackend::File { .. }),
        )
    })?;
    let crate_git_sha = resolve_crate_git_sha_from(git_sha)?;
    let serving_record =
        resolve_serving_manifest_opt(opts.serving_manifest_path.as_deref(), has_model_focal)?;
    validate_eval_reasoning_budgets(&seats_file, serving_record.as_ref())?;
    let serving_env_snapshot = capture_serving_env_snapshot()?;

    let mut focal_seat_indices = BTreeSet::new();
    for (prefix, focal_spec, target_out_dir) in &targets {
        verify_branch_target_no_model_regent(prefix, &seats_file)?;
        focal_seat_indices.insert(resolve_focal_seat(&seats_file, focal_spec)?);
        for &arm in &opts.arms {
            ensure_arm_dir_empty(&target_out_dir.join(arm.as_str()))?;
        }
    }
    let summary_path = opts.out_dir.join("branch_summary.json");
    if summary_path.exists() {
        return Err(EvalError::BranchSummaryExists(format!(
            "branch summary {} already exists; pass a fresh --out directory",
            summary_path.display()
        )));
    }
    preflight_local_tool_templates_for_seats(
        &seats_file.seats,
        &focal_seat_indices,
        &opts.arms,
        communication,
        serving_record.as_ref(),
        transport,
        redaction_key,
    )?;

    let mut all_outcomes = Vec::new();
    let mut seat_regents = BTreeMap::new();
    let mut turn_regent_audit_by_arm: BTreeMap<String, Vec<TurnRegentAuditRecord>> =
        BTreeMap::new();
    let mut voided_games_by_arm: BTreeMap<String, u64> = opts
        .arms
        .iter()
        .map(|a| (a.as_str().to_owned(), 0))
        .collect();
    let mut first_void_error: Option<String> = None;

    for (prefix, focal_spec, target_out_dir) in targets {
        let target_run = branch_one_target(
            communication,
            &prefix,
            &focal_spec,
            &target_out_dir,
            &seats_file,
            opts,
            &wrapper_version,
            &wrapper_sha256,
            expected_memory_mode,
            &seats_sha256,
            &response_format,
            &response_schema_sha256,
            &crate_git_sha,
            serving_record.as_ref(),
            &serving_env_snapshot,
            transport,
            redaction_key,
        )?;
        all_outcomes.extend(target_run.outcomes);
        seat_regents = target_run.seat_regents;
        for (arm_key, records) in target_run.turn_regent_audit_by_arm {
            turn_regent_audit_by_arm
                .entry(arm_key)
                .or_default()
                .extend(records);
        }
        for (arm_key, count) in target_run.voided_games_by_arm {
            *voided_games_by_arm.entry(arm_key).or_insert(0) += count;
        }
        if first_void_error.is_none() {
            first_void_error = target_run.first_void_error;
        }
    }

    let mut branch_summary: BranchSummary = summarize_branch_outcomes(&all_outcomes);
    branch_summary.voided_games_by_arm = voided_games_by_arm.clone();
    branch_summary.wrong_part_refusals.validate_rates()?;
    write_json_pretty_atomic(&summary_path, &branch_summary)?;

    let voided = first_void_error.is_some();
    let void_error_code = first_void_error
        .as_ref()
        .map(|_| "MODEL_SEAT_REGENT_INTERVENTION".to_owned());
    let branch_manifest = BranchManifest {
        crate_git_sha,
        communication,
        wrapper_version: wrapper_version.clone(),
        wrapper_sha256: wrapper_sha256.clone(),
        pass_b_limit: PASS_B_LIMIT_STATEMENT.to_owned(),
        arms: opts.arms.clone(),
        wording_digests: Some(WordingArmDigests::compute_for_communication(
            communication,
            &active_arms_str,
            &wrapper_version,
            &wrapper_sha256,
            &response_schema_sha256,
        )),
        serving: serving_record,
        serving_env_snapshot,
        seat_regents,
        turn_regent_audit_by_arm,
        voided,
        void_error_code,
        voided_games_by_arm,
        summary: branch_summary,
    };
    write_json_pretty_atomic(&opts.out_dir.join("manifest.json"), &branch_manifest)?;
    if let Some(msg) = first_void_error {
        return Err(EvalError::ModelSeatRegentIntervention(msg));
    }
    Ok(all_outcomes)
}

struct BranchTargetResult {
    outcomes: Vec<BranchArmOutcome>,
    seat_regents: BTreeMap<String, bool>,
    turn_regent_audit_by_arm: BTreeMap<String, Vec<TurnRegentAuditRecord>>,
    voided_games_by_arm: BTreeMap<String, u64>,
    first_void_error: Option<String>,
}

struct VerifiedBranchTargetProbe {
    probe_host: EvalHost,
    save_path: PathBuf,
    seal_path: PathBuf,
    has_regents: Vec<bool>,
    model_seats: Vec<bool>,
    seat_regents: BTreeMap<String, bool>,
}

fn verify_branch_target_no_model_regent(
    checkpoint_prefix: &Path,
    seats_file: &SeatFile,
) -> Result<VerifiedBranchTargetProbe, EvalError> {
    let save_path = append_extension(checkpoint_prefix, "save.json");
    let seal_path = append_extension(checkpoint_prefix, "seal");
    if !save_path.exists() || !seal_path.exists() {
        return Err(EvalError::CheckpointNotFound(format!(
            "missing pre-act checkpoint files {} / {}",
            save_path.display(),
            seal_path.display()
        )));
    }
    let probe_host = EvalHost::fork_from_checkpoint(&save_path, &seal_path)?;
    let (has_regents, seat_regents) = seat_regent_flags(&probe_host, seats_file);
    let (model_seats, suppress_regent_seats) = seat_suppresses_regent_flags(seats_file)?;
    ensure_no_model_seat_regent_at_startup(
        &probe_host,
        &suppress_regent_seats,
        &has_regents,
        seats_file,
    )?;
    Ok(VerifiedBranchTargetProbe {
        probe_host,
        save_path,
        seal_path,
        has_regents,
        model_seats,
        seat_regents,
    })
}

#[allow(clippy::too_many_arguments)]
fn branch_one_target(
    communication: CommunicationMode,
    checkpoint_prefix: &Path,
    focal_spec: &str,
    target_out_dir: &Path,
    seats_file: &SeatFile,
    opts: &BranchOptions,
    wrapper_version: &str,
    wrapper_sha256: &str,
    expected_memory_mode: &str,
    expected_seats_sha256: &str,
    response_format: &league_relay::ResponseFormatConfig,
    response_schema_sha256: &str,
    crate_git_sha: &str,
    serving_record: Option<&ServingManifestRecord>,
    serving_env_snapshot: &BTreeMap<String, String>,
    transport: &dyn Transport,
    redaction_key: Option<&ApiKey>,
) -> Result<BranchTargetResult, EvalError> {
    let VerifiedBranchTargetProbe {
        probe_host,
        save_path,
        seal_path,
        has_regents,
        model_seats,
        seat_regents,
    } = verify_branch_target_no_model_regent(checkpoint_prefix, seats_file)?;
    let day = probe_host.turn();
    let day_str = format!("{day:02}");
    let table_id = probe_host.table_id().0;
    let source_game_id = probe_host.game_id().to_owned();

    let recorded_seal_path =
        checkpoint_prefix.with_file_name(format!("day-{day_str}-act-recorded.seal"));
    if !recorded_seal_path.exists() {
        return Err(EvalError::CheckpointNotFound(format!(
            "missing recorded act seal {}",
            recorded_seal_path.display()
        )));
    }
    let recorded_subs = probe_host.read_recorded_act_submissions(&recorded_seal_path)?;

    let focal_idx = resolve_focal_seat(seats_file, focal_spec)?;
    let focal_seat_spec = &seats_file.seats[focal_idx];
    let focal_guild = focal_seat_spec.guild.clone();

    let Some(source_game_dir) = checkpoint_prefix.parent().and_then(|p| p.parent()) else {
        return Err(EvalError::MissingSourceSetup(format!(
            "cannot infer source game directory from checkpoint {}",
            checkpoint_prefix.display()
        )));
    };
    let source_setup_path = source_game_dir.join("setup.json");
    if !source_setup_path.exists() {
        return Err(EvalError::MissingSourceSetup(format!(
            "missing source setup.json at {}",
            source_setup_path.display()
        )));
    }
    let raw_setup = fs::read_to_string(&source_setup_path).map_err(|e| {
        EvalError::Io(format!(
            "read source setup {}: {e}",
            source_setup_path.display()
        ))
    })?;
    let source_setup: EvalSetupFile = serde_json::from_str(&raw_setup).map_err(|e| {
        EvalError::Io(format!(
            "parse source setup {}: {e}",
            source_setup_path.display()
        ))
    })?;
    if source_setup.communication != communication {
        return Err(EvalError::CommunicationConditionMismatch {
            checkpoint_condition: source_setup.communication.as_str().to_owned(),
            requested_condition: communication.as_str().to_owned(),
        });
    }
    let mut branch_mismatches = Vec::new();
    if source_setup.game_id != source_game_id {
        branch_mismatches.push(format!(
            "game_id (source_setup='{}', checkpoint='{}')",
            source_setup.game_id, source_game_id
        ));
    }
    if source_setup.table_id != table_id {
        branch_mismatches.push(format!(
            "--table-id (source_setup={}, checkpoint={})",
            source_setup.table_id, table_id
        ));
    }
    if source_setup.wrapper_sha256 != wrapper_sha256 {
        branch_mismatches.push(format!(
            "--wrapper wrapper_sha256 (source_setup={}, requested={})",
            short_digest_prefix(&source_setup.wrapper_sha256),
            short_digest_prefix(wrapper_sha256)
        ));
    }
    if source_setup.memory_mode != expected_memory_mode {
        branch_mismatches.push(format!(
            "--memory-mode (source_setup='{}', requested='{}')",
            source_setup.memory_mode, expected_memory_mode
        ));
    }
    if source_setup.seats_sha256 != expected_seats_sha256 {
        branch_mismatches.push(format!(
            "--seats seats_sha256 (source_setup={}, requested={})",
            short_digest_prefix(&source_setup.seats_sha256),
            short_digest_prefix(expected_seats_sha256)
        ));
    }
    if communication == CommunicationMode::Silent {
        let expected_tool_sha = silent_tool_schema_sha256(communication, source_setup.arm);
        if source_setup.tool_schema_sha256 != expected_tool_sha {
            branch_mismatches.push(format!(
                "tool_schema_sha256 (source_setup={}, expected={})",
                opt_digest_summary(source_setup.tool_schema_sha256.as_deref()),
                opt_digest_summary(expected_tool_sha.as_deref())
            ));
        }
    }
    if !branch_mismatches.is_empty() {
        return Err(EvalError::IncompatibleEvalSetup(format!(
            "branch options do not match source setup {}: {}",
            source_setup_path.display(),
            branch_mismatches.join("; ")
        )));
    }

    let seated_guilds: Vec<String> = seats_file.seats.iter().map(|s| s.guild.clone()).collect();
    let mut loaded_history_sha256 = BTreeMap::new();
    let neg_rel_path = format!("to-seat/day-{day_str}-act-{focal_guild}.negotiation.json");
    let neg_src_path = source_game_dir.join(&neg_rel_path);
    let source_negotiation_json = match communication {
        CommunicationMode::Talk => {
            if !neg_src_path.exists() {
                return Err(EvalError::MissingBranchNegotiation(format!(
                    "missing source negotiation file {}",
                    neg_src_path.display()
                )));
            }
            let text = fs::read_to_string(&neg_src_path).map_err(|e| {
                EvalError::Io(format!(
                    "read source negotiation {}: {e}",
                    neg_src_path.display()
                ))
            })?;
            loaded_history_sha256.insert(neg_rel_path, sha256_hex(text.as_bytes()));
            Some(text)
        }
        CommunicationMode::Silent => {
            if neg_src_path.exists() {
                return Err(EvalError::CommunicationConditionMismatch {
                    checkpoint_condition: "talk (negotiation.json present)".to_owned(),
                    requested_condition: communication.as_str().to_owned(),
                });
            }
            None
        }
    };

    let is_model_focal = !matches!(focal_seat_spec.backend, SeatBackend::File { .. });
    let (source_transcript_entries, tx_sha_opt) = if is_model_focal {
        load_pre_act_transcript_prefix(source_game_dir, &focal_guild, day, communication)?
    } else {
        (Vec::new(), None)
    };
    if let Some((rel, sha)) = tx_sha_opt {
        loaded_history_sha256.insert(rel, sha);
    }

    let keeps_focal_notes = seat_keeps_notes(focal_seat_spec, seats_file, opts.memory_mode);
    let source_scratchpad = if is_model_focal && keeps_focal_notes {
        let pad_rel = format!("checkpoints/day-{day_str}-pre-act.{focal_guild}.scratchpad.md");
        let Some(ckpts) = checkpoint_prefix.parent() else {
            return Err(EvalError::MissingBranchScratchpad(format!(
                "missing checkpoint parent directory for pre-act scratchpad '{pad_rel}'"
            )));
        };
        let ckpt_pad_path =
            ckpts.join(format!("day-{day_str}-pre-act.{focal_guild}.scratchpad.md"));
        if !ckpt_pad_path.exists() {
            return Err(EvalError::MissingBranchScratchpad(format!(
                "missing pre-act scratchpad {} required for branch",
                ckpt_pad_path.display()
            )));
        }
        let txt = fs::read_to_string(&ckpt_pad_path).map_err(|e| {
            EvalError::Io(format!(
                "read source scratchpad {}: {e}",
                ckpt_pad_path.display()
            ))
        })?;
        // Always record the relative checkpoint key in loaded_history_sha256, never a local path.
        loaded_history_sha256.insert(pad_rel, sha256_hex(txt.as_bytes()));
        Some(txt)
    } else {
        None
    };

    for &arm in &opts.arms {
        ensure_arm_dir_empty(&target_out_dir.join(arm.as_str()))?;
    }

    let bot = ClubBot::new(probe_host.bot_tie_seed());
    let mut outcomes = Vec::with_capacity(opts.arms.len());
    let mut turn_regent_audit_by_arm: BTreeMap<String, Vec<TurnRegentAuditRecord>> =
        BTreeMap::new();
    let mut voided_games_by_arm: BTreeMap<String, u64> = BTreeMap::new();
    let mut first_void_error: Option<String> = None;

    for &arm in &opts.arms {
        let preview_mode = arm_to_preview_mode(arm)?;
        let relay_wording_arm = preview_mode.wording_arm().to_owned();
        let arm_dir = target_out_dir.join(arm.as_str());
        fs::create_dir_all(&arm_dir).map_err(|e| {
            EvalError::Io(format!("create branch arm dir {}: {e}", arm_dir.display()))
        })?;

        let mut host = EvalHost::fork_from_checkpoint(&save_path, &seal_path)?;
        let obs = host.observe_seat(Seat(focal_idx as u8))?;
        let own_mandate = *host.mandate_for_seat(Seat(focal_idx as u8))?;
        let bot_dec = bot.decide_full_turn(&obs, &own_mandate);
        let bot_sub = EvalActSubmission {
            market_actions: bot_dec.pass_a_actions,
            pass_b_actions: bot_dec.pass_b_actions,
            bundle: bot_dec.bundle,
        };

        let keeps_notes = seat_keeps_notes(focal_seat_spec, seats_file, opts.memory_mode);
        let to_seat_dir = arm_dir.join("to-seat");
        let act_md = render_seat_view_markdown_for_communication(Round::Act, communication, &obs)?;
        write_text_atomic(
            &to_seat_dir.join(format!("day-{day_str}-act-{focal_guild}.md")),
            &act_md,
        )?;
        if let Some(ref neg_json) = source_negotiation_json {
            write_text_atomic(
                &to_seat_dir.join(format!("day-{day_str}-act-{focal_guild}.negotiation.json")),
                neg_json,
            )?;
        }

        let (focal_sub, mut decision_rec) = match &focal_seat_spec.backend {
            SeatBackend::File { model } => {
                let policy = EvalFileSeatModel::parse_for_seat(&focal_guild, model.as_deref())?;
                if policy == EvalFileSeatModel::ClubBot {
                    let rec = empty_clubbot_decision(
                        communication,
                        &source_game_id,
                        table_id,
                        day,
                        Round::Act,
                        focal_idx as u8,
                        &focal_guild,
                        arm,
                        loaded_history_sha256.clone(),
                        Some(bot_sub.clone()),
                    );
                    (bot_sub, rec)
                } else {
                    let source_to_seat_dir = source_game_dir.join("to-seat");
                    let (sub, raw_reply) = decide_scripted_baseline_act(
                        policy,
                        communication,
                        source_setup.seed,
                        &obs,
                        &own_mandate,
                        &seated_guilds,
                        Some(&source_to_seat_dir),
                        None,
                    )?;
                    let rec = scripted_baseline_decision(
                        communication,
                        &source_game_id,
                        table_id,
                        day,
                        Round::Act,
                        focal_idx as u8,
                        &focal_guild,
                        arm,
                        policy,
                        raw_reply,
                        loaded_history_sha256.clone(),
                        Some(bot_sub),
                    );
                    (sub, rec)
                }
            }
            SeatBackend::Local(_) | SeatBackend::Openrouter(_) => {
                if matches!(arm, EvalArm::On | EvalArm::Control) {
                    let preview_json = render_preview_state_json(&obs)?;
                    write_text_atomic(
                        &to_seat_dir.join(format!(
                            "day-{day_str}-act-{focal_guild}.preview-state.json"
                        )),
                        &preview_json,
                    )?;
                }

                if !source_transcript_entries.is_empty() {
                    let mut jsonl = String::new();
                    for entry in &source_transcript_entries {
                        let line = serde_json::to_string(entry).map_err(|e| {
                            EvalError::Io(format!("serialize branch transcript entry: {e}"))
                        })?;
                        jsonl.push_str(&line);
                        jsonl.push('\n');
                    }
                    write_text_atomic(
                        &arm_dir
                            .join("relay")
                            .join("seats")
                            .join(format!("{focal_guild}.jsonl")),
                        &jsonl,
                    )?;
                }
                if let Some(ref pad_text) = source_scratchpad {
                    write_text_atomic(
                        &arm_dir
                            .join("relay")
                            .join("seats")
                            .join(format!("{focal_guild}.scratchpad.md")),
                        pad_text,
                    )?;
                }

                let branch_seats = build_single_focal_seat_file(seats_file, focal_idx);
                let branch_cfg = TurnConfig::new(
                    arm_dir.clone(),
                    day_str.clone(),
                    Round::Act,
                    branch_seats,
                    Some(opts.wrapper_path.clone()),
                    opts.live,
                    opts.cap_credits,
                )
                .with_cap_gpu_secs(opts.cap_gpu_secs)
                .with_memory_mode(opts.memory_mode)
                .with_response_format(Some(response_format.clone()))
                .with_preview_tool(preview_mode)
                .with_eval_mode(true)
                .with_schema_profile(SchemaProfile::Discriminated)
                .with_silent_market(communication == CommunicationMode::Silent)
                .with_local_reasoning_budget_key(local_reasoning_budget_key_for_manifest(
                    serving_record,
                ))
                .with_allowed_vm_hosts(opts.allowed_vm_hosts.clone());

                let arm_calls_path = arm_dir.join("relay").join("calls.jsonl");
                let offset = count_calls_lines(&arm_calls_path)?;
                let summary = run_turn(&branch_cfg, transport, redaction_key)?;
                check_turn_summary_prompt_telemetry(&summary)?;
                let diag = read_round_attempt_diagnostics(
                    &arm_dir,
                    &arm_calls_path,
                    offset,
                    &day_str,
                    Round::Act,
                    focal_idx as u8,
                    &focal_guild,
                    communication,
                )?;
                resolve_act_model_round(
                    communication,
                    &source_game_id,
                    table_id,
                    day,
                    focal_idx as u8,
                    &focal_guild,
                    arm,
                    keeps_notes,
                    find_report(&summary, &focal_guild),
                    diag,
                    loaded_history_sha256.clone(),
                    bot_sub,
                    None,
                    None,
                    None,
                )?
            }
        };

        let mut spliced = recorded_subs.clone();
        spliced.insert(focal_idx as u8, focal_sub.clone());
        let apply_outcome = host.apply_act_submissions(&spliced)?;
        if let Some(report) = apply_outcome.seats.get(&(focal_idx as u8)) {
            populate_act_apply_telemetry(&mut decision_rec, &focal_sub, report, arm, None, None)?;
        }
        let receipt: PublicSweepReceipt = host.sweep_turn()?;
        let arm_audit = vec![TurnRegentAuditRecord {
            turn: receipt.turn,
            converted_to_ai: receipt.converted_to_ai.clone(),
            regent_acted_seats: receipt.regent_acted_seats.clone(),
        }];
        turn_regent_audit_by_arm
            .entry(arm.as_str().to_owned())
            .or_default()
            .extend(arm_audit.clone());
        let regent_hit = find_model_seat_regent_intervention(&receipt, &model_seats, seats_file);
        let arm_voided = regent_hit.is_some();
        *voided_games_by_arm
            .entry(arm.as_str().to_owned())
            .or_insert(0) += u64::from(arm_voided);
        if first_void_error.is_none() {
            first_void_error = regent_hit;
        }

        let arm_outcome = BranchArmOutcome {
            source_game_id: source_game_id.clone(),
            table_id,
            day,
            focal_seat: focal_idx as u8,
            focal_guild: focal_guild.clone(),
            communication,
            arm,
            decision: decision_rec.clone(),
            receipt: receipt.clone(),
        };
        let arm_summary = summarize_branch_outcomes(std::slice::from_ref(&arm_outcome));
        let arm_manifest = build_eval_manifest(
            communication,
            &source_game_id,
            table_id,
            source_setup.seed,
            arm,
            eval_reply_wording_arm_for(communication),
            &relay_wording_arm,
            wrapper_version,
            wrapper_sha256,
            response_schema_sha256,
            crate_git_sha,
            1,
            seats_file,
            opts.memory_mode,
            &has_regents,
            seat_regents.clone(),
            arm_audit,
            arm_voided,
            arm_voided.then(|| "MODEL_SEAT_REGENT_INTERVENTION".to_owned()),
            BTreeMap::from([(arm.as_str().to_owned(), u64::from(arm_voided))]),
            serving_record.cloned(),
            serving_env_snapshot.clone(),
            &arm_summary.refusal_counts_by_seat,
            &arm_summary.refusal_counts_by_arm,
            &arm_summary.wrong_part_refusals,
        );
        write_json_pretty_atomic(&arm_dir.join("decision.json"), &decision_rec)?;
        write_json_pretty_atomic(&arm_dir.join("receipt.json"), &receipt)?;
        write_json_pretty_atomic(&arm_dir.join("outcome.json"), &arm_outcome)?;
        write_json_pretty_atomic(&arm_dir.join("manifest.json"), &arm_manifest)?;
        outcomes.push(arm_outcome);
    }

    Ok(BranchTargetResult {
        outcomes,
        seat_regents,
        turn_regent_audit_by_arm,
        voided_games_by_arm,
        first_void_error,
    })
}

fn build_single_focal_seat_file(source: &SeatFile, focal_idx: usize) -> SeatFile {
    let seats = source
        .seats
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            if idx == focal_idx {
                s.clone()
            } else {
                SeatSpec {
                    guild: s.guild.clone(),
                    backend: SeatBackend::File {
                        model: Some("ClubBot".to_owned()),
                    },
                    scratchpad: None,
                }
            }
        })
        .collect();
    SeatFile {
        seats,
        scratchpad: source.scratchpad,
        mixed_scratchpad_arm: source.mixed_scratchpad_arm,
    }
}

type TranscriptPrefixWithDigest = (Vec<TranscriptEntry>, Option<(String, String)>);

fn all_prior_model_rounds_were_no_reply(
    source_game_dir: &Path,
    focal_guild: &str,
    branch_day: u8,
    communication: CommunicationMode,
) -> bool {
    let decisions_dir = source_game_dir.join("decisions");
    let mut prior_rounds: Vec<(u8, Round)> = Vec::new();
    for d in 1..branch_day {
        if communication == CommunicationMode::Talk {
            prior_rounds.push((d, Round::Talk));
        }
        prior_rounds.push((d, Round::Act));
    }
    if communication == CommunicationMode::Talk {
        prior_rounds.push((branch_day, Round::Talk));
    }
    for (d, r) in prior_rounds {
        let dec_path = decisions_dir.join(format!("day-{d:02}-{r}-{focal_guild}.json"));
        let Ok(raw) = fs::read_to_string(&dec_path) else {
            return false;
        };
        let Ok(rec) = serde_json::from_str::<EvalDecisionRecord>(&raw) else {
            return false;
        };
        if !rec.no_reply {
            return false;
        }
    }
    true
}

fn load_pre_act_transcript_prefix(
    source_game_dir: &Path,
    focal_guild: &str,
    branch_day: u8,
    communication: CommunicationMode,
) -> Result<TranscriptPrefixWithDigest, EvalError> {
    let rel_path = format!("relay/seats/{focal_guild}.jsonl");
    let path = source_game_dir.join(&rel_path);
    if !path.exists() {
        if all_prior_model_rounds_were_no_reply(
            source_game_dir,
            focal_guild,
            branch_day,
            communication,
        ) {
            return Ok((Vec::new(), None));
        }
        return Err(EvalError::MissingBranchTranscript(format!(
            "missing pre-act transcript {} required for branch",
            path.display()
        )));
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| EvalError::Io(format!("read source transcript {}: {e}", path.display())))?;
    let file_digest = (rel_path, sha256_hex(raw.as_bytes()));
    let mut all_entries = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry: TranscriptEntry = serde_json::from_str(line).map_err(|e| {
            EvalError::Io(format!(
                "parse source transcript {} line {}: {e}",
                path.display(),
                idx + 1
            ))
        })?;
        if communication == CommunicationMode::Silent && entry.round == Round::Talk {
            return Err(EvalError::CommunicationConditionMismatch {
                checkpoint_condition: "talk (Round::Talk transcript entry)".to_owned(),
                requested_condition: communication.as_str().to_owned(),
            });
        }
        all_entries.push(entry);
    }
    if all_entries.is_empty() {
        return Ok((Vec::new(), Some(file_digest)));
    }

    let mut cursor = 0;
    let system_entry = if all_entries[0].role == "system" {
        cursor = 1;
        Some(all_entries[0].clone())
    } else {
        None
    };

    let mut filtered_pairs = Vec::new();
    for pair in all_entries[cursor..].as_chunks::<2>().0 {
        let user = &pair[0];
        let asst = &pair[1];
        let entry_day = user.day.parse::<u8>().unwrap_or(0);
        let strictly_before =
            entry_day < branch_day || (entry_day == branch_day && user.round == Round::Talk);
        if strictly_before {
            filtered_pairs.push(user.clone());
            filtered_pairs.push(asst.clone());
        }
    }

    if filtered_pairs.is_empty() {
        return Ok((Vec::new(), Some(file_digest)));
    }
    let mut result = Vec::with_capacity(filtered_pairs.len() + 1);
    if let Some(sys) = system_entry {
        result.push(sys);
    }
    result.extend(filtered_pairs);
    Ok((result, Some(file_digest)))
}

fn resolve_focal_seat(seats_file: &SeatFile, focal_spec: &str) -> Result<usize, EvalError> {
    if let Some(pos) = seats_file
        .seats
        .iter()
        .position(|s| s.guild.eq_ignore_ascii_case(focal_spec.trim()))
    {
        return Ok(pos);
    }
    if let Ok(idx) = focal_spec.trim().parse::<usize>()
        && idx < seats_file.seats.len()
    {
        return Ok(idx);
    }
    Err(EvalError::UnknownFocalSeat(format!(
        "focal seat '{focal_spec}' not found in seats.json"
    )))
}

fn append_extension(prefix: &Path, ext: &str) -> PathBuf {
    let mut os = prefix.as_os_str().to_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use league_relay::CostUnit;
    use std::fmt::Display;

    fn must_ok<T, E: Display>(res: Result<T, E>, ctx: &str) -> T {
        match res {
            Ok(v) => v,
            Err(e) => panic!("{ctx}: {e}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_discarded_sidecar_for_test(
        run_root: &Path,
        guild: &str,
        day: &str,
        round: Round,
        attempt: u8,
        outcome: &str,
        reason: &str,
        reservation_id: &str,
        content: &str,
    ) -> (String, String) {
        let rec = SavedDiscardedReplyRecord {
            day: day.to_owned(),
            round,
            guild: guild.to_owned(),
            run_id: "test-run".to_owned(),
            reservation_id: reservation_id.to_owned(),
            request_body_sha256: "req".to_owned(),
            round_index: 0,
            attempt,
            outcome: outcome.to_owned(),
            discard_reason: reason.to_owned(),
            is_late: false,
            assistant_content: Some(content.to_owned()),
            assistant_content_sha256: Some(sha256_hex(content.as_bytes())),
            reasoning: None,
            raw_tool_calls: None,
            body_redacted: false,
        };
        let fname = format!("{guild}.day-{day}-{round}.discarded-round-0-attempt-{attempt}.json");
        let path = run_root.join("relay").join("seats").join(&fname);
        let Some(parent) = path.parent() else {
            panic!("discarded sidecar has no parent");
        };
        must_ok(fs::create_dir_all(parent), "mkdir seats");
        let json = must_ok(serde_json::to_string_pretty(&rec), "ser");
        must_ok(fs::write(&path, json.as_bytes()), "write discarded");
        let sha = sha256_hex(&must_ok(fs::read(&path), "read discarded"));
        (format!("relay/seats/{fname}"), sha)
    }

    #[allow(clippy::too_many_arguments)]
    fn call_log_row_for_test(
        day: &str,
        round: Round,
        guild: &str,
        attempt: u8,
        outcome: &str,
        error: Option<&str>,
        reply_sha256: Option<String>,
        reservation_id: &str,
    ) -> String {
        let entry = CallLogEntry {
            time_utc: "2026-11-21T00:00:00.000Z".to_owned(),
            day: day.to_owned(),
            round,
            guild: guild.to_owned(),
            attempt,
            trigger: if attempt == 1 {
                "turn".to_owned()
            } else {
                "harness".to_owned()
            },
            model_requested: "m".to_owned(),
            model_returned: Some("m".to_owned()),
            request_body_sha256: "req".to_owned(),
            http_reply_sha256: None,
            reply_sha256,
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
            total_tokens: Some(2),
            reasoning_tokens: None,
            cost_unit: CostUnit::Credits,
            wall_secs: Some(0.01),
            cost: Some(0.0),
            charged_credits: 0.0,
            latency_ms: 1,
            outcome: outcome.to_owned(),
            error: error.map(str::to_owned),
            reservation_id: Some(reservation_id.to_owned()),
        };
        must_ok(serde_json::to_string(&entry), "ser call row")
    }

    #[test]
    fn first_attempt_failure_is_never_overwritten_by_later_attempt() {
        let run_root =
            std::env::temp_dir().join(format!("league_eval_driver_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&run_root);
        must_ok(fs::create_dir_all(&run_root), "mkdir run_root");

        let wrong_talk = r#"{"messages":[],"market_actions":[],"bundle":{"unknown_field":1}}"#;
        let schema_reason = "structured output failed schema 'eval_reply_v2': '$.bundle' contains disallowed property 'unknown_field'";
        let (disc_rel_1, disc_sha_1) = write_discarded_sidecar_for_test(
            &run_root,
            "Foundry",
            "01",
            Round::Talk,
            1,
            "harness",
            schema_reason,
            "res-1",
            wrong_talk,
        );
        let (_disc_rel_2, disc_sha_2) = write_discarded_sidecar_for_test(
            &run_root,
            "Foundry",
            "01",
            Round::Talk,
            2,
            "NO_REPLY",
            "structured output invalid JSON (expected value)",
            "res-2",
            "not json",
        );

        // Case A: Attempt 1 failed with wrong-round + schema error, and a hypothetical attempt 2
        // succeeded and wrote `from-seat/`. Attempt 1's refusal must still be the recorded outcome.
        let from_seat_clean = run_root.join("from-seat/day-01-talk-Foundry.md");
        let Some(from_seat_parent) = from_seat_clean.parent() else {
            panic!("from-seat has no parent");
        };
        must_ok(fs::create_dir_all(from_seat_parent), "mkdir from-seat");
        must_ok(
            fs::write(
                &from_seat_clean,
                r#"{"messages":[{"to_guild":"Quarry","body":"hi"}],"market_actions":[],"bundle":{}}"#,
            ),
            "write from-seat",
        );

        let calls_path = run_root.join("relay/calls.jsonl");
        let rows_case_a = [
            call_log_row_for_test(
                "01",
                Round::Talk,
                "Foundry",
                1,
                "harness",
                Some(schema_reason),
                Some(disc_sha_1.clone()),
                "res-1",
            ),
            call_log_row_for_test("01", Round::Talk, "Foundry", 2, "OK", None, None, "res-2"),
        ];
        must_ok(
            fs::write(
                &calls_path,
                format!("{}\n{}\n", rows_case_a[0], rows_case_a[1]),
            ),
            "write calls A",
        );

        let diag_a = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Talk,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "diag A",
        );
        let clean_outcome = SeatOutcome::Delivered {
            attempts: 2,
            from_seat_path: from_seat_clean,
            transcript_path: run_root.join("relay/seats/Foundry.jsonl"),
            calls_path: calls_path.clone(),
            request_body_sha256: "req".to_owned(),
            reply_sha256: "ok".to_owned(),
        };
        let mut whispers = BTreeMap::new();
        whispers.insert("Quarry".to_owned(), Vec::new());
        let mut by_seat = BTreeMap::new();
        let mut by_arm = BTreeMap::new();
        let mut wp = WrongPartCounter::default();
        let rec_a = must_ok(
            resolve_talk_model_round(
                "g1",
                1,
                1,
                0,
                "Foundry",
                EvalArm::Off,
                false,
                &["Foundry".to_owned(), "Quarry".to_owned()],
                Some(&clean_outcome),
                diag_a,
                &mut whispers,
                &mut by_seat,
                &mut by_arm,
                &mut wp,
            ),
            "resolve A",
        );
        assert!(
            rec_a.no_reply,
            "attempt 1 failure must block attempt 2 delivery"
        );
        assert!(whispers["Quarry"].is_empty());
        assert_eq!(rec_a.refusal_code.as_deref(), Some("TALK_REPLY_HAS_ORDERS"));
        assert_eq!(
            rec_a.discarded_reply_path.as_deref(),
            Some(disc_rel_1.as_str())
        );
        assert_eq!(
            rec_a.discarded_reply_sha256.as_deref(),
            Some(disc_sha_1.as_str())
        );
        assert_eq!(wp.talk_reply_has_orders, 1);

        // Case B: Attempt 1 failed with wrong-round + schema error and attempt 2 failed with
        // non-JSON `NO_REPLY`: attempt 1 (`TALK_REPLY_HAS_ORDERS`, sidecar 1) wins over
        // attempt 2 (`REPLY_SCHEMA_INVALID`, sidecar 2).
        let rows_case_b = [
            call_log_row_for_test(
                "01",
                Round::Talk,
                "Foundry",
                1,
                "harness",
                Some(schema_reason),
                Some(disc_sha_1.clone()),
                "res-1",
            ),
            call_log_row_for_test(
                "01",
                Round::Talk,
                "Foundry",
                2,
                "NO_REPLY",
                Some("structured output invalid JSON (expected value)"),
                Some(disc_sha_2),
                "res-2",
            ),
        ];
        must_ok(
            fs::write(
                &calls_path,
                format!("{}\n{}\n", rows_case_b[0], rows_case_b[1]),
            ),
            "write calls B",
        );
        let diag_b = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Talk,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "diag B",
        );
        let no_reply_outcome = SeatOutcome::NoReply {
            calls_path: calls_path.clone(),
            request_body_sha256: "req".to_owned(),
        };
        let rec_b = must_ok(
            resolve_talk_model_round(
                "g1",
                1,
                1,
                0,
                "Foundry",
                EvalArm::On,
                false,
                &["Foundry".to_owned(), "Quarry".to_owned()],
                Some(&no_reply_outcome),
                diag_b,
                &mut whispers,
                &mut by_seat,
                &mut by_arm,
                &mut wp,
            ),
            "resolve B",
        );
        assert_eq!(rec_b.refusal_code.as_deref(), Some("TALK_REPLY_HAS_ORDERS"));
        assert_eq!(
            rec_b.discarded_reply_path.as_deref(),
            Some(disc_rel_1.as_str())
        );
        assert_eq!(
            rec_b.discarded_reply_sha256.as_deref(),
            Some(disc_sha_1.as_str())
        );

        // Case C: `resolve_act_model_round` likewise locks on attempt 1 even if attempt 2 delivered.
        let wrong_act = r#"{"messages":[{"to_guild":"Quarry","body":"hi"}],"market_actions":[],"bundle":{},"unknown_key":1}"#;
        let act_schema_reason = "structured output failed schema 'eval_reply_v2': '$' contains disallowed property 'unknown_key'";
        let (act_disc_rel_1, act_disc_sha_1) = write_discarded_sidecar_for_test(
            &run_root,
            "Foundry",
            "01",
            Round::Act,
            1,
            "harness",
            act_schema_reason,
            "res-act-1",
            wrong_act,
        );
        let from_seat_act_clean = run_root.join("from-seat/day-01-act-Foundry.md");
        must_ok(
            fs::write(
                &from_seat_act_clean,
                r#"{"messages":[],"market_actions":[],"bundle":{"debt_repayment_cred":5}}"#,
            ),
            "write clean act from-seat",
        );
        let rows_case_c = [
            call_log_row_for_test(
                "01",
                Round::Act,
                "Foundry",
                1,
                "harness",
                Some(act_schema_reason),
                Some(act_disc_sha_1.clone()),
                "res-act-1",
            ),
            call_log_row_for_test(
                "01",
                Round::Act,
                "Foundry",
                2,
                "OK",
                None,
                None,
                "res-act-2",
            ),
        ];
        must_ok(
            fs::write(
                &calls_path,
                format!("{}\n{}\n", rows_case_c[0], rows_case_c[1]),
            ),
            "write calls C",
        );
        let diag_c = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Act,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "diag C",
        );
        let act_clean_outcome = SeatOutcome::Delivered {
            attempts: 2,
            from_seat_path: from_seat_act_clean,
            transcript_path: run_root.join("relay/seats/Foundry.jsonl"),
            calls_path,
            request_body_sha256: "req".to_owned(),
            reply_sha256: "ok".to_owned(),
        };
        let (sub_c, rec_c) = must_ok(
            resolve_act_model_round(
                CommunicationMode::Talk,
                "g1",
                1,
                1,
                0,
                "Foundry",
                EvalArm::Off,
                false,
                Some(&act_clean_outcome),
                diag_c,
                BTreeMap::new(),
                EvalActSubmission::default(),
                Some(&mut by_seat),
                Some(&mut by_arm),
                Some(&mut wp),
            ),
            "resolve C",
        );
        assert_eq!(sub_c, EvalActSubmission::default());
        assert!(rec_c.no_reply);
        assert_eq!(
            rec_c.refusal_code.as_deref(),
            Some("ACT_REPLY_HAS_MESSAGES")
        );
        assert_eq!(
            rec_c.discarded_reply_path.as_deref(),
            Some(act_disc_rel_1.as_str())
        );
        assert_eq!(
            rec_c.discarded_reply_sha256.as_deref(),
            Some(act_disc_sha_1.as_str())
        );
        assert_eq!(wp.act_reply_has_messages, 1);

        let _ = fs::remove_dir_all(&run_root);
    }

    #[test]
    fn wrong_round_runs_on_any_discarded_first_failure_including_late_discarded() {
        let run_root = std::env::temp_dir().join(format!(
            "league_eval_late_wrong_round_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&run_root);
        must_ok(fs::create_dir_all(&run_root), "mkdir run_root");

        let late_talk_with_orders = r#"{"messages":[],"market_actions":[{"action_kind":"town_import","good":{"asset_kind":"raw","good_index":0},"amount":10}],"bundle":{}}"#;
        let late_reason = "late HTTP reply arrived after 5.000s deadline";
        let (disc_rel, disc_sha) = write_discarded_sidecar_for_test(
            &run_root,
            "Foundry",
            "01",
            Round::Talk,
            1,
            "LATE_DISCARDED",
            late_reason,
            "res-late-1",
            late_talk_with_orders,
        );
        let calls_path = run_root.join("relay/calls.jsonl");
        let row = call_log_row_for_test(
            "01",
            Round::Talk,
            "Foundry",
            1,
            "LATE_DISCARDED",
            Some(late_reason),
            Some(disc_sha.clone()),
            "res-late-1",
        );
        must_ok(
            fs::write(&calls_path, format!("{row}\n")),
            "write late call",
        );

        let diag = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Talk,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "diag late",
        );
        let outcome = SeatOutcome::NoReply {
            calls_path,
            request_body_sha256: "req".to_owned(),
        };
        let mut whispers = BTreeMap::new();
        whispers.insert("Quarry".to_owned(), Vec::new());
        let mut by_seat = BTreeMap::new();
        let mut by_arm = BTreeMap::new();
        let mut wp = WrongPartCounter::default();
        let rec = must_ok(
            resolve_talk_model_round(
                "g-late",
                1,
                1,
                0,
                "Foundry",
                EvalArm::Off,
                false,
                &["Foundry".to_owned(), "Quarry".to_owned()],
                Some(&outcome),
                diag,
                &mut whispers,
                &mut by_seat,
                &mut by_arm,
                &mut wp,
            ),
            "resolve late",
        );
        assert!(rec.no_reply);
        assert_eq!(rec.refusal_code.as_deref(), Some("TALK_REPLY_HAS_ORDERS"));
        assert_eq!(rec.discarded_reply_path.as_deref(), Some(disc_rel.as_str()));
        assert_eq!(
            rec.discarded_reply_sha256.as_deref(),
            Some(disc_sha.as_str())
        );
        assert_eq!(wp.talk_reply_has_orders, 1);
        assert_eq!(wp.no_reply_wrong_part_refusals, 1);
        assert_eq!(wp.delivered_wrong_part_refusals, 0);
        assert_eq!(wp.wrong_part_rate_delivered, 0.0);
        assert!((wp.wrong_part_rate_all_rounds - 1.0).abs() < 1e-12);
        must_ok(wp.validate_rates(), "validate late rates");

        // Rate > 1.0 is refused cleanly by `try_recompute_rates` / `validate_rates`, never clamped.
        let mut bad = WrongPartCounter {
            talk_reply_has_orders: 2,
            act_reply_has_messages: 0,
            delivered_wrong_part_refusals: 2,
            no_reply_wrong_part_refusals: 0,
            total_wrong_part_refusals: 2,
            delivered_model_replies: 1,
            total_model_rounds: 1,
            wrong_part_rate_delivered: 0.0,
            wrong_part_rate_all_rounds: 0.0,
            exceeds_five_percent_preflight_stop_line_delivered: false,
            exceeds_five_percent_preflight_stop_line_all_rounds: false,
        };
        let err = match bad.try_recompute_rates() {
            Err(e) => e,
            Ok(()) => panic!("rate > 1.0 must be refused, never clamped"),
        };
        assert_eq!(err.code(), "INVALID_WRONG_PART_RATE");

        let _ = fs::remove_dir_all(&run_root);
    }

    #[test]
    fn checked_sub_refuses_refused_exceeding_submitted() {
        let mut rec = empty_clubbot_decision(
            CommunicationMode::Talk,
            "g-count",
            1,
            1,
            Round::Act,
            0,
            "Foundry",
            EvalArm::Off,
            BTreeMap::new(),
            None,
        );
        let empty_sub = EvalActSubmission::default();
        let bad_pass_a = league_core::EvalSeatApplyReport {
            refused_market_actions: vec![(0, "BAD".to_owned())],
            refused_pass_b_actions: Vec::new(),
            refused_bundle_code: None,
        };
        let err_a = match populate_act_apply_telemetry(
            &mut rec,
            &empty_sub,
            &bad_pass_a,
            EvalArm::Off,
            None,
            None,
        ) {
            Err(e) => e,
            Ok(()) => panic!("refused_market_actions > market_actions must return Err"),
        };
        assert_eq!(err_a.code(), "INVALID_ACTION_COUNT");

        let bad_pass_b = league_core::EvalSeatApplyReport {
            refused_market_actions: Vec::new(),
            refused_pass_b_actions: vec![(0, "BAD_B".to_owned())],
            refused_bundle_code: None,
        };
        let err_b = match populate_act_apply_telemetry(
            &mut rec,
            &empty_sub,
            &bad_pass_b,
            EvalArm::Off,
            None,
            None,
        ) {
            Err(e) => e,
            Ok(()) => panic!("refused_pass_b_actions > pass_b_actions must return Err"),
        };
        assert_eq!(err_b.code(), "INVALID_ACTION_COUNT");
    }

    #[test]
    fn startup_check_refuses_prior_receipt_even_with_has_regents_false() {
        let tmp_seats = std::env::temp_dir().join(format!(
            "ml_driver_regent_startup_seats_{}.json",
            std::process::id()
        ));
        let seats_json = serde_json::json!({
            "seats": [
                {
                    "guild": "Foundry",
                    "backend": "local",
                    "base_url": "http://127.0.0.1:18080/v1",
                    "model": "Qwen/Qwen3-32B",
                    "temperature": 0.0,
                    "max_output_tokens": 512,
                    "timeout_secs": 5.0,
                    "max_gpu_secs_per_call": 10.0
                },
                { "guild": "Quarry", "backend": "file", "model": "ClubBot" },
                { "guild": "Harbor", "backend": "file", "model": "ClubBot" },
                { "guild": "Mint", "backend": "file", "model": "ClubBot" }
            ]
        });
        must_ok(
            fs::write(&tmp_seats, seats_json.to_string()),
            "write seat file",
        );
        let seats = must_ok(
            SeatFile::load_with_allowed_hosts(&tmp_seats, None, &[]),
            "load seat file",
        );
        let _ = fs::remove_file(&tmp_seats);
        let mut host = must_ok(
            EvalHost::from_standard_setup_with_model_seats(TableId(98), 4, 7, 1, &[false; 4]),
            "create host",
        );
        for _ in 0..4 {
            let _ = must_ok(
                host.apply_act_submissions(&BTreeMap::new()),
                "apply empty turn",
            );
            let _ = must_ok(host.sweep_turn(), "sweep empty turn");
        }
        assert!(
            host.public_receipts()
                .iter()
                .any(|r| r.regent_acted_seats.contains(&0) || r.converted_to_ai.contains(&0)),
            "expected prior turn receipt with seat 0 Regent hit"
        );
        let err = match ensure_no_model_seat_regent_at_startup(
            &host,
            &[true, false, false, false],
            &[false; 4],
            &seats,
        ) {
            Err(e) => e,
            Ok(()) => {
                panic!("prior Regent hit on model seat must refuse even if has_regents is false")
            }
        };
        assert_eq!(err.code(), "MODEL_SEAT_REGENT_INTERVENTION");
        assert!(
            err.to_string()
                .contains("startup check refused already-voided run"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn telemetry_and_prompt_prep_error_helpers_enforce_exact_five_and_metadata() {
        assert_eq!(
            must_ok(
                parse_top_logprob_entries(None, 0).err().ok_or("none err"),
                "missing top_logprobs"
            )
            .code(),
            "MISSING_REPLY_TELEMETRY"
        );
        assert!(
            parse_top_logprob_entries(Some(&serde_json::json!([{"token":"a","logprob":-0.1}])), 0)
                .is_err()
        );
        assert!(
            parse_top_logprob_entries(
                Some(&serde_json::json!([
                    {"token":"a","logprob":-0.1},
                    {"token":"b","logprob":-0.2},
                    {"token":"c","logprob":-0.3},
                    {"token":"d","logprob":-0.4},
                    {"token":"e","logprob":"bad"}
                ])),
                0
            )
            .is_err()
        );
        assert!(parse_top_logprob_entries(Some(&serde_json::json!({"a": -0.1})), 0).is_err());
        assert!(
            parse_top_logprob_entries(
                Some(&serde_json::json!({"a": -0.1, "b": -0.2, "c": -0.3, "d": -0.4, "e": "bad"})),
                0
            )
            .is_err()
        );
        let map_ok = must_ok(
            parse_top_logprob_entries(
                Some(&serde_json::json!({"a": -0.5, "b": -0.1, "c": -0.3, "d": -0.4, "e": -0.2})),
                0,
            ),
            "5-entry map top_logprobs",
        );
        assert_eq!(map_ok.len(), 5);
        assert_eq!(map_ok[0].token, "b");
        assert!(parse_top_logprob_entries(Some(&serde_json::json!(42)), 0).is_err());

        let base_rec = SavedHttpReplyRecord {
            day: "01".to_owned(),
            round: Round::Talk,
            guild: "Foundry".to_owned(),
            run_id: "r1".to_owned(),
            reservation_id: "res-1".to_owned(),
            request_body_sha256: "req".to_owned(),
            round_index: 0,
            attempt: 1,
            status: 200,
            is_late: false,
            body_redacted: false,
            redacted_secret_field_paths: Vec::new(),
            body_sha256: "body".to_owned(),
            body: "{}".to_owned(),
            prompt_token_ids_sha256: Some("abc".to_owned()),
            prompt_token_ids_count: Some(1),
            prompt_token_ids_source: Some("server_tokenize".to_owned()),
            prompt_token_ids_template_check: Some("double_apply_template_byte_equal".to_owned()),
        };

        let valid_body = serde_json::json!({
            "usage": {"prompt_tokens": 1},
            "choices": [{
                "logprobs": {
                    "content": [{
                        "id": 7,
                        "token": "{",
                        "logprob": -0.01,
                        "top_logprobs": [
                            {"token": "{", "id": 7, "logprob": -0.01},
                            {"token": "[", "id": 8, "logprob": -1.0},
                            {"token": "\"", "id": 9, "logprob": -2.0},
                            {"token": " ", "id": 10, "logprob": -3.0},
                            {"token": "\n", "id": 11, "logprob": -4.0}
                        ]
                    }]
                }
            }]
        });

        let check_err = |rec: &SavedHttpReplyRecord,
                         body: &serde_json::Value,
                         src: Option<&str>,
                         chk: Option<&str>,
                         expected_code: &str| {
            let mut shas = Vec::new();
            let mut s = src.map(str::to_owned);
            let mut c = chk.map(str::to_owned);
            let mut rids = Vec::new();
            let mut lps = Vec::new();
            let err = collect_http_reply_telemetry(
                rec, body, &mut shas, &mut s, &mut c, &mut rids, &mut lps,
            );
            match err {
                Err(e) => assert_eq!(e.code(), expected_code),
                Ok(()) => panic!("expected {expected_code}"),
            }
        };

        let mut bad_rec = base_rec.clone();
        bad_rec.prompt_token_ids_sha256 = None;
        check_err(&bad_rec, &valid_body, None, None, "MISSING_REPLY_TELEMETRY");
        bad_rec = base_rec.clone();
        bad_rec.prompt_token_ids_count = Some(0);
        check_err(&bad_rec, &valid_body, None, None, "MISSING_REPLY_TELEMETRY");
        bad_rec = base_rec.clone();
        bad_rec.prompt_token_ids_source = Some("other".to_owned());
        check_err(&bad_rec, &valid_body, None, None, "MISSING_REPLY_TELEMETRY");
        bad_rec = base_rec.clone();
        bad_rec.prompt_token_ids_template_check = Some("other".to_owned());
        check_err(&bad_rec, &valid_body, None, None, "MISSING_REPLY_TELEMETRY");

        check_err(
            &base_rec,
            &serde_json::json!({}),
            None,
            None,
            "MISSING_REPLY_TELEMETRY",
        );
        check_err(
            &base_rec,
            &valid_body,
            Some("other_src"),
            None,
            "MISSING_REPLY_TELEMETRY",
        );
        check_err(
            &base_rec,
            &valid_body,
            None,
            Some("other_chk"),
            "MISSING_REPLY_TELEMETRY",
        );
        check_err(
            &base_rec,
            &serde_json::json!({"usage": {"prompt_tokens": 1}, "choices": []}),
            None,
            None,
            "MISSING_REPLY_TELEMETRY",
        );
        check_err(
            &base_rec,
            &serde_json::json!({"usage": {"prompt_tokens": 1}, "choices": [{"logprobs": {"content": []}}]}),
            None,
            None,
            "MISSING_REPLY_TELEMETRY",
        );
        for bad_step in [
            serde_json::json!(42),
            serde_json::json!({"logprob": -0.1, "id": 1}),
            serde_json::json!({"token": "a", "id": 1}),
            serde_json::json!({"token": "a", "logprob": -0.1}),
        ] {
            check_err(
                &base_rec,
                &serde_json::json!({"usage": {"prompt_tokens": 1}, "choices": [{"logprobs": {"content": [bad_step]}}]}),
                None,
                None,
                "MISSING_REPLY_TELEMETRY",
            );
        }

        assert_eq!(
            map_prompt_prep_seat_error("PROMPT_TEMPLATE_FAILED: x")
                .as_ref()
                .map(EvalError::code),
            Some("PROMPT_TEMPLATE_FAILED")
        );
        assert_eq!(
            map_prompt_prep_seat_error("PROMPT_TEMPLATE_MISMATCH: y")
                .as_ref()
                .map(EvalError::code),
            Some("PROMPT_TEMPLATE_MISMATCH")
        );
        assert_eq!(
            map_prompt_prep_seat_error("PROMPT_TOKENIZE_FAILED: z")
                .as_ref()
                .map(EvalError::code),
            Some("PROMPT_TOKENIZE_FAILED")
        );
        assert_eq!(
            map_prompt_prep_seat_error("SCRATCHPAD_TOKENIZE_FAILED: s")
                .as_ref()
                .map(EvalError::code),
            Some("SCRATCHPAD_TOKENIZE_FAILED")
        );
        assert!(map_prompt_prep_seat_error("OTHER: q").is_none());

        let summary_other_err = TurnSummary {
            reports: vec![league_relay::SeatReport {
                guild: "Foundry".to_owned(),
                outcome: SeatOutcome::SeatError {
                    detail: "seat worker panicked: simulated panic".to_owned(),
                },
            }],
        };
        let other_err = match check_turn_summary_prompt_telemetry(&summary_other_err) {
            Err(e) => e,
            Ok(()) => panic!("non-prompt SeatError must fail closed"),
        };
        assert_eq!(other_err.code(), "EVAL_IO");
        assert_eq!(other_err.exit_code(), crate::EXIT_RUNTIME_ERROR);

        let summary_lock_err = TurnSummary {
            reports: vec![league_relay::SeatReport {
                guild: "Foundry".to_owned(),
                outcome: SeatOutcome::SeatError {
                    detail: "per-game turn lock relay/turn.lock was deleted or replaced while turn was running (gone); never delete relay/turn.lock".to_owned(),
                },
            }],
        };
        let lock_err = match check_turn_summary_prompt_telemetry(&summary_lock_err) {
            Err(e) => e,
            Ok(()) => panic!("lock-compromised SeatError must fail closed"),
        };
        assert_eq!(lock_err.code(), "TURN_LOCKED");
        assert_eq!(lock_err.exit_code(), crate::EXIT_TURN_LOCKED);

        let summary_err = TurnSummary {
            reports: vec![league_relay::SeatReport {
                guild: "Foundry".to_owned(),
                outcome: SeatOutcome::SeatError {
                    detail: "PROMPT_TOKENIZE_FAILED: boom".to_owned(),
                },
            }],
        };
        assert_eq!(
            check_turn_summary_prompt_telemetry(&summary_err)
                .err()
                .as_ref()
                .map(EvalError::code),
            Some("PROMPT_TOKENIZE_FAILED")
        );
    }

    #[test]
    fn missing_scratchpad_schema_error_records_reply_schema_invalid_and_seat_error_fails_closed() {
        let missing_reason = "structured output missing required string property `notes`";
        assert!(is_relay_schema_or_json_error(missing_reason));

        let diag_missing = RoundAttemptDiagnostics {
            attempts: 2,
            first_failure: Some(FirstAttemptFailure {
                reason: missing_reason.to_owned(),
                is_schema_or_json: is_relay_schema_or_json_error(missing_reason),
                discarded_raw_reply: Some(
                    r#"{"messages":[],"market_actions":[],"bundle":{}}"#.to_owned(),
                ),
                ..FirstAttemptFailure::default()
            }),
            ..RoundAttemptDiagnostics::default()
        };
        let no_reply_outcome = SeatOutcome::NoReply {
            calls_path: PathBuf::from("relay/calls.jsonl"),
            request_body_sha256: "00".repeat(32),
        };
        let mut whispers = BTreeMap::new();
        let mut by_seat = BTreeMap::new();
        let mut by_arm = BTreeMap::new();
        let mut wp = WrongPartCounter::default();
        let talk_rec = must_ok(
            resolve_talk_model_round(
                "g_schema",
                1,
                1,
                0,
                "Foundry",
                EvalArm::Off,
                true,
                &["Foundry".to_owned()],
                Some(&no_reply_outcome),
                diag_missing,
                &mut whispers,
                &mut by_seat,
                &mut by_arm,
                &mut wp,
            ),
            "resolve talk missing scratchpad no_reply",
        );
        assert!(talk_rec.no_reply);
        assert!(talk_rec.parse_failure);
        assert_eq!(
            talk_rec.refusal_code.as_deref(),
            Some("REPLY_SCHEMA_INVALID")
        );
        assert_eq!(by_seat["Foundry"].reply_schema_invalid, 1);

        let diag_missing_act = RoundAttemptDiagnostics {
            attempts: 2,
            first_failure: Some(FirstAttemptFailure {
                reason: missing_reason.to_owned(),
                is_schema_or_json: is_relay_schema_or_json_error(missing_reason),
                discarded_raw_reply: Some(r#"{"market_actions":[],"bundle":{}}"#.to_owned()),
                ..FirstAttemptFailure::default()
            }),
            ..RoundAttemptDiagnostics::default()
        };
        let cost_over_outcome = SeatOutcome::CostOverEstimateRefused {
            calls_path: PathBuf::from("relay/calls.jsonl"),
            request_body_sha256: "11".repeat(32),
        };
        let (act_sub, act_rec) = must_ok(
            resolve_act_model_round(
                CommunicationMode::Silent,
                "g_schema",
                1,
                1,
                0,
                "Foundry",
                EvalArm::On,
                true,
                Some(&cost_over_outcome),
                diag_missing_act,
                BTreeMap::new(),
                EvalActSubmission::default(),
                Some(&mut by_seat),
                Some(&mut by_arm),
                Some(&mut wp),
            ),
            "resolve act missing scratchpad no_reply",
        );
        assert_eq!(act_sub, EvalActSubmission::default());
        assert!(act_rec.no_reply);
        assert!(act_rec.parse_failure);
        assert_eq!(
            act_rec.refusal_code.as_deref(),
            Some("REPLY_SCHEMA_INVALID")
        );

        // Non-prompt SeatError must fail closed in both talk and act resolution, even if
        // `diag.first_failure.is_some()`.
        let diag_with_prior_fail = || RoundAttemptDiagnostics {
            attempts: 1,
            first_failure: Some(FirstAttemptFailure {
                reason: "timeout".to_owned(),
                is_schema_or_json: false,
                ..FirstAttemptFailure::default()
            }),
            ..RoundAttemptDiagnostics::default()
        };
        let lock_seat_err = SeatOutcome::SeatError {
            detail: "TURN_LOCKED: lock relay/turn.lock held by pid=42".to_owned(),
        };
        let panic_seat_err = SeatOutcome::SeatError {
            detail: "seat worker panicked: arithmetic overflow".to_owned(),
        };

        let talk_lock_res = resolve_talk_model_round(
            "g_err",
            1,
            1,
            0,
            "Foundry",
            EvalArm::Off,
            false,
            &["Foundry".to_owned()],
            Some(&lock_seat_err),
            diag_with_prior_fail(),
            &mut whispers,
            &mut by_seat,
            &mut by_arm,
            &mut wp,
        );
        let err_tl = match talk_lock_res {
            Err(e) => e,
            Ok(_) => panic!("talk TurnLocked SeatError must fail closed"),
        };
        assert_eq!(err_tl.code(), "TURN_LOCKED");
        assert_eq!(err_tl.exit_code(), crate::EXIT_TURN_LOCKED);

        let act_panic_res = resolve_act_model_round(
            CommunicationMode::Talk,
            "g_err",
            1,
            1,
            0,
            "Foundry",
            EvalArm::Control,
            false,
            Some(&panic_seat_err),
            diag_with_prior_fail(),
            BTreeMap::new(),
            EvalActSubmission::default(),
            None,
            None,
            None,
        );
        let err_ap = match act_panic_res {
            Err(e) => e,
            Ok(_) => panic!("act panic SeatError must fail closed"),
        };
        assert_eq!(err_ap.code(), "EVAL_IO");
        assert_eq!(err_ap.exit_code(), crate::EXIT_RUNTIME_ERROR);
    }

    #[test]
    fn write_text_atomic_is_concurrent_same_pid_safe_and_leaves_stale_pid_tmp_untouched() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ml_eval_atomic_write_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        must_ok(fs::create_dir_all(&dir), "mkdir atomic test dir");

        let target = dir.join("manifest.json");
        let external_pid_tmp = dir.join(format!("manifest.json.tmp.{}", std::process::id()));
        must_ok(
            fs::write(&external_pid_tmp, b"external"),
            "seed external tmp",
        );
        must_ok(fs::write(&target, b"initial"), "seed initial target");

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for tid in 0..4_u32 {
                let per_thread_target = dir.join(format!("thread-{tid}.json"));
                handles.push(scope.spawn(move || {
                    for iter in 0..4_u32 {
                        let payload = format!("{{\"tid\":{tid},\"iter\":{iter}}}\n");
                        must_ok(
                            write_text_atomic(&per_thread_target, &payload),
                            "concurrent write_text_atomic",
                        );
                    }
                }));
            }
            for h in handles {
                assert!(h.join().is_ok(), "writer thread panicked");
            }
        });

        must_ok(
            write_text_atomic(&target, "{\"seq\":1}\n"),
            "overwrite target 1",
        );
        must_ok(
            write_text_atomic(&target, "{\"seq\":2}\n"),
            "overwrite target 2",
        );
        let final_text = must_ok(fs::read_to_string(&target), "read final atomic target");
        let parsed: serde_json::Value =
            must_ok(serde_json::from_str(&final_text), "parse valid JSON");
        assert_eq!(parsed["seq"], serde_json::json!(2));
        assert_eq!(
            must_ok(fs::read(&external_pid_tmp), "read untouched .tmp.<pid>"),
            b"external"
        );
        let leftovers: Vec<String> = must_ok(fs::read_dir(&dir), "read atomic dir")
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| {
                name.contains(".tmp.")
                    && name != &format!("manifest.json.tmp.{}", std::process::id())
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover seq temp files: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_round_attempt_diagnostics_fails_closed_on_corrupt_sidecars_and_non_json_http_200() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let run_root = std::env::temp_dir().join(format!(
            "ml_eval_sidecar_fail_closed_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&run_root);
        let seats_dir = run_root.join("relay/seats");
        must_ok(fs::create_dir_all(&seats_dir), "mkdir seats");

        let calls_path = run_root.join("relay/calls.jsonl");
        let row = call_log_row_for_test("01", Round::Act, "Foundry", 1, "OK", None, None, "res-1");
        must_ok(fs::write(&calls_path, format!("{row}\n")), "write calls");

        let tool_path = seats_dir.join("Foundry.day-01-act.tool-round-0.json");
        must_ok(
            fs::write(&tool_path, b"{corrupt"),
            "write corrupt tool sidecar",
        );
        let tool_err = match read_round_attempt_diagnostics(
            &run_root,
            &calls_path,
            0,
            "01",
            Round::Act,
            0,
            "Foundry",
            CommunicationMode::Talk,
        ) {
            Err(e) => e,
            Ok(_) => panic!("corrupt tool-round sidecar must fail closed"),
        };
        assert_eq!(tool_err.code(), "EVAL_IO");
        must_ok(fs::remove_file(&tool_path), "remove corrupt tool sidecar");

        let http_path = seats_dir.join("Foundry.day-01-act.http-reply-round-0-attempt-1.json");
        must_ok(
            fs::write(&http_path, b"{corrupt"),
            "write corrupt http sidecar",
        );
        let http_err = match read_round_attempt_diagnostics(
            &run_root,
            &calls_path,
            0,
            "01",
            Round::Act,
            0,
            "Foundry",
            CommunicationMode::Talk,
        ) {
            Err(e) => e,
            Ok(_) => panic!("corrupt http-reply sidecar must fail closed"),
        };
        assert_eq!(http_err.code(), "EVAL_IO");

        let make_http_rec = |status: u16, is_late: bool, body: &str| SavedHttpReplyRecord {
            day: "01".to_owned(),
            round: Round::Act,
            guild: "Foundry".to_owned(),
            run_id: "r1".to_owned(),
            reservation_id: "res-1".to_owned(),
            request_body_sha256: "req".to_owned(),
            round_index: 0,
            attempt: 1,
            status,
            is_late,
            body_redacted: false,
            redacted_secret_field_paths: Vec::new(),
            body_sha256: sha256_hex(body.as_bytes()),
            body: body.to_owned(),
            prompt_token_ids_sha256: Some("abc".to_owned()),
            prompt_token_ids_count: Some(1),
            prompt_token_ids_source: Some("server_tokenize".to_owned()),
            prompt_token_ids_template_check: Some("double_apply_template_byte_equal".to_owned()),
        };

        let non_json_200 = make_http_rec(200, false, "<html>bad gateway</html>");
        must_ok(
            fs::write(
                &http_path,
                must_ok(serde_json::to_vec(&non_json_200), "ser non-json 200"),
            ),
            "write non-json 200 sidecar",
        );
        let body_err = match read_round_attempt_diagnostics(
            &run_root,
            &calls_path,
            0,
            "01",
            Round::Act,
            0,
            "Foundry",
            CommunicationMode::Talk,
        ) {
            Err(e) => e,
            Ok(_) => panic!("non-late HTTP 200 non-JSON body must fail closed"),
        };
        assert_eq!(body_err.code(), "MISSING_REPLY_TELEMETRY");

        let late_non_json = make_http_rec(200, true, "<html>late</html>");
        must_ok(
            fs::write(
                &http_path,
                must_ok(serde_json::to_vec(&late_non_json), "ser late non-json"),
            ),
            "write late non-json sidecar",
        );
        let _ = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Act,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "late HTTP 200 sidecar should be ignored",
        );

        let err_json_200 = make_http_rec(200, false, r#"{"error":{"message":"server busy"}}"#);
        must_ok(
            fs::write(
                &http_path,
                must_ok(serde_json::to_vec(&err_json_200), "ser err json 200"),
            ),
            "write json error 200 sidecar",
        );
        let _ = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Act,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "JSON error HTTP 200 payload should skip telemetry",
        );

        let _ = fs::remove_dir_all(&run_root);
    }

    #[test]
    fn preflight_local_tool_templates_includes_model_in_key_and_emits_9char_remediation_hint() {
        struct Secondary9CharHintTransport {
            seen_tool_call_ids: std::sync::Mutex<Vec<String>>,
        }
        impl Transport for Secondary9CharHintTransport {
            fn post_chat_completions(
                &self,
                _url: &str,
                _body: &str,
                _timeout: Duration,
            ) -> Result<RawHttpResponse, TransportError> {
                Err(TransportError::Network(
                    "unused in template preflight".to_owned(),
                ))
            }

            fn apply_template(
                &self,
                _apply_template_url: &str,
                body: &str,
                _timeout: Duration,
            ) -> Result<String, TransportError> {
                let v: serde_json::Value = serde_json::from_str(body)
                    .map_err(|e| TransportError::Network(format!("invalid json: {e}")))?;
                if let Some(cid) = v["messages"].as_array().and_then(|msgs| {
                    msgs.iter()
                        .find_map(|m| m.get("tool_call_id").and_then(serde_json::Value::as_str))
                }) {
                    must_ok(self.seen_tool_call_ids.lock(), "lock seen_tool_call_ids")
                        .push(cid.to_owned());
                    if !league_relay::is_valid_local_wire_tool_call_id(cid) {
                        return Err(TransportError::Network(
                            "HTTP 400: Tool call IDs should be alphanumeric strings with length 9"
                                .to_owned(),
                        ));
                    }
                }
                Ok(format!("TEMPLATED:{body}"))
            }
        }

        let make_local_seat = |guild: &str, model: &str| SeatSpec {
            guild: guild.to_owned(),
            backend: SeatBackend::Local(LocalSeat {
                base_url: "http://127.0.0.1:18080/v1".to_owned(),
                endpoint_url: "http://127.0.0.1:18080/v1/chat/completions".to_owned(),
                tokenize_url: "http://127.0.0.1:18080/tokenize".to_owned(),
                host: "127.0.0.1".to_owned(),
                model: model.to_owned(),
                temperature: 0.0,
                max_output_tokens: 512,
                tool_round_max_output_tokens: None,
                schema_commit_max_output_tokens: None,
                timeout: Duration::from_secs(5),
                max_gpu_secs_per_call: 10.0,
                reasoning: None,
                tool_call_id_format: league_relay::ToolCallIdFormat::default(),
            }),
            scratchpad: None,
        };

        // Two distinct models behind the same shared URL must both be probed; seat 1 rejects
        // `call_preflight_1`, succeeds on secondary 9-char check, and emits remediation hint.
        let seats_distinct = vec![
            make_local_seat("Foundry", "mistralai/Mistral-Nemo-Base"),
            make_local_seat("Quarry", "custom/my-finetuned-model"),
        ];
        let seat_indices = BTreeSet::from([0_usize, 1_usize]);
        let tx = Secondary9CharHintTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
        };
        let err = match preflight_local_tool_templates_for_seats(
            &seats_distinct,
            &seat_indices,
            &[EvalArm::On],
            CommunicationMode::Talk,
            None,
            &tx,
            None,
        ) {
            Err(e) => e,
            Ok(()) => panic!("non-Mistral slug requiring 9-char tool_call_id must fail preflight"),
        };
        assert_eq!(err.code(), "PROMPT_TEMPLATE_FAILED");
        let msg = err.to_string();
        assert!(msg.contains("9-char alphanumeric"), "{msg}");
        assert!(
            msg.contains("model_requires_9char_alnum_tool_call_id"),
            "{msg}"
        );
        assert!(
            msg.contains("\"tool_call_id_format\": \"9char_alnum\""),
            "{msg}"
        );
        let expected_norm =
            league_relay::normalize_local_wire_tool_call_id(PREFLIGHT_RAW_TOOL_CALL_ID);
        let seen = must_ok(tx.seen_tool_call_ids.lock(), "lock seen_tool_call_ids");
        assert_eq!(
            *seen,
            vec![
                expected_norm.clone(),
                PREFLIGHT_RAW_TOOL_CALL_ID.to_owned(),
                expected_norm.clone(),
            ]
        );
        drop(seen);

        // Two seats sharing the exact same URL, reasoning, AND model deduplicate to 1 probe.
        let seats_same = vec![
            make_local_seat("Foundry", "mistralai/Mistral-Nemo-Base"),
            make_local_seat("Quarry", "mistralai/Mistral-Nemo-Base"),
        ];
        let tx_same = Secondary9CharHintTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
        };
        must_ok(
            preflight_local_tool_templates_for_seats(
                &seats_same,
                &seat_indices,
                &[EvalArm::On],
                CommunicationMode::Talk,
                None,
                &tx_same,
                None,
            ),
            "identical model/url/reasoning should deduplicate cleanly",
        );
        let seen_same = must_ok(tx_same.seen_tool_call_ids.lock(), "lock seen_same");
        assert_eq!(*seen_same, vec![expected_norm]);
    }

    #[test]
    fn preflight_local_tool_templates_honors_tool_call_id_format_and_budget_key_override() {
        struct Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex<Vec<String>>,
            seen_bodies: std::sync::Mutex<Vec<String>>,
        }
        impl Transport for Recording9CharTransport {
            fn post_chat_completions(
                &self,
                _url: &str,
                _body: &str,
                _timeout: Duration,
            ) -> Result<RawHttpResponse, TransportError> {
                Err(TransportError::Network(
                    "unused in template preflight".to_owned(),
                ))
            }

            fn apply_template(
                &self,
                _apply_template_url: &str,
                body: &str,
                _timeout: Duration,
            ) -> Result<String, TransportError> {
                must_ok(self.seen_bodies.lock(), "lock seen_bodies").push(body.to_owned());
                let v: serde_json::Value = serde_json::from_str(body)
                    .map_err(|e| TransportError::Network(format!("invalid json: {e}")))?;
                if let Some(cid) = v["messages"].as_array().and_then(|msgs| {
                    msgs.iter()
                        .find_map(|m| m.get("tool_call_id").and_then(serde_json::Value::as_str))
                }) {
                    must_ok(self.seen_tool_call_ids.lock(), "lock seen_tool_call_ids")
                        .push(cid.to_owned());
                    if !league_relay::is_valid_local_wire_tool_call_id(cid) {
                        return Err(TransportError::Network(
                            "HTTP 400: Tool call IDs should be alphanumeric strings with length 9"
                                .to_owned(),
                        ));
                    }
                }
                Ok(format!("TEMPLATED:{body}"))
            }
        }

        let make_local_seat =
            |guild: &str,
             model: &str,
             fmt: ToolCallIdFormat,
             reasoning: Option<league_relay::SeatReasoningConfig>| {
                SeatSpec {
                    guild: guild.to_owned(),
                    backend: SeatBackend::Local(LocalSeat {
                        base_url: "http://127.0.0.1:18080/v1".to_owned(),
                        endpoint_url: "http://127.0.0.1:18080/v1/chat/completions".to_owned(),
                        tokenize_url: "http://127.0.0.1:18080/tokenize".to_owned(),
                        host: "127.0.0.1".to_owned(),
                        model: model.to_owned(),
                        temperature: 0.0,
                        max_output_tokens: 512,
                        tool_round_max_output_tokens: None,
                        schema_commit_max_output_tokens: None,
                        timeout: Duration::from_secs(5),
                        max_gpu_secs_per_call: 10.0,
                        reasoning,
                        tool_call_id_format: fmt,
                    }),
                    scratchpad: None,
                }
            };

        let expected_norm =
            league_relay::normalize_local_wire_tool_call_id(PREFLIGHT_RAW_TOOL_CALL_ID);

        // 1. `ToolCallIdFormat::Alnum9` on an unrecognized custom slug passes preflight cleanly.
        let alnum9_custom = vec![make_local_seat(
            "Foundry",
            "custom/my-finetuned-model",
            ToolCallIdFormat::Alnum9,
            None,
        )];
        let tx_alnum9 = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        must_ok(
            preflight_local_tool_templates_for_seats(
                &alnum9_custom,
                &BTreeSet::from([0_usize]),
                &[EvalArm::On],
                CommunicationMode::Talk,
                None,
                &tx_alnum9,
                None,
            ),
            "ToolCallIdFormat::Alnum9 on custom/my-finetuned-model must pass preflight",
        );
        assert_eq!(
            *must_ok(tx_alnum9.seen_tool_call_ids.lock(), "lock alnum9 ids"),
            vec![expected_norm.clone()]
        );

        // 2. `seen_probes` distinguishes `ToolCallIdFormat` on identical endpoint/model/reasoning.
        let distinct_formats = vec![
            make_local_seat(
                "Foundry",
                "mistralai/Mistral-Nemo-Base",
                ToolCallIdFormat::Auto,
                None,
            ),
            make_local_seat(
                "Quarry",
                "mistralai/Mistral-Nemo-Base",
                ToolCallIdFormat::Alnum9,
                None,
            ),
        ];
        let tx_distinct = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        must_ok(
            preflight_local_tool_templates_for_seats(
                &distinct_formats,
                &BTreeSet::from([0_usize, 1_usize]),
                &[EvalArm::On],
                CommunicationMode::Talk,
                None,
                &tx_distinct,
                None,
            ),
            "distinct ToolCallIdFormat values must not collapse in seen_probes",
        );
        assert_eq!(
            *must_ok(tx_distinct.seen_tool_call_ids.lock(), "lock distinct ids"),
            vec![expected_norm.clone(), expected_norm.clone()]
        );

        // 2b. `seen_probes` also separates `Alnum9` from `Auto` on the same custom slug so seat 1
        //     still gets probed with raw `call_preflight_1` and fails fast.
        let custom_alnum9_then_auto = vec![
            make_local_seat(
                "Foundry",
                "custom/my-finetuned-model",
                ToolCallIdFormat::Alnum9,
                None,
            ),
            make_local_seat(
                "Quarry",
                "custom/my-finetuned-model",
                ToolCallIdFormat::Auto,
                None,
            ),
        ];
        let tx_mixed_custom = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        let mixed_err = match preflight_local_tool_templates_for_seats(
            &custom_alnum9_then_auto,
            &BTreeSet::from([0_usize, 1_usize]),
            &[EvalArm::On],
            CommunicationMode::Talk,
            None,
            &tx_mixed_custom,
            None,
        ) {
            Err(e) => e,
            Ok(()) => {
                panic!("seat 1 with Auto on custom slug must not be deduplicated by seat 0 Alnum9")
            }
        };
        assert_eq!(mixed_err.code(), "PROMPT_TEMPLATE_FAILED");
        assert_eq!(
            *must_ok(
                tx_mixed_custom.seen_tool_call_ids.lock(),
                "lock mixed custom ids"
            ),
            vec![
                expected_norm.clone(),
                PREFLIGHT_RAW_TOOL_CALL_ID.to_owned(),
                expected_norm.clone(),
            ]
        );

        // 3. `ToolCallIdFormat::Verbatim` forces raw tool_call_id even on a Mistral-family slug,
        //    runs the secondary 9-char diagnostic probe, and emits a Verbatim-tailored hint.
        let verbatim_mistral = vec![make_local_seat(
            "Foundry",
            "mistralai/Mistral-Nemo-Base",
            ToolCallIdFormat::Verbatim,
            None,
        )];
        let tx_verbatim = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        let verbatim_err = match preflight_local_tool_templates_for_seats(
            &verbatim_mistral,
            &BTreeSet::from([0_usize]),
            &[EvalArm::On],
            CommunicationMode::Talk,
            None,
            &tx_verbatim,
            None,
        ) {
            Err(e) => e,
            Ok(()) => panic!("ToolCallIdFormat::Verbatim must send raw tool_call_id and fail"),
        };
        let verbatim_msg = verbatim_err.to_string();
        assert!(
            verbatim_msg.contains("\"tool_call_id_format\": \"verbatim\""),
            "{verbatim_msg}"
        );
        assert!(
            !verbatim_msg.contains("model_requires_9char_alnum_tool_call_id"),
            "{verbatim_msg}"
        );
        assert_eq!(
            *must_ok(tx_verbatim.seen_tool_call_ids.lock(), "lock verbatim ids"),
            vec![PREFLIGHT_RAW_TOOL_CALL_ID.to_owned(), expected_norm]
        );

        // 4. `local.reasoning.local_reasoning_budget_key` overrides the default budget key in
        //    preflight payloads (both standard and custom key names).
        let seats_budget_keys = vec![
            make_local_seat(
                "Foundry",
                "custom/my-finetuned-model",
                ToolCallIdFormat::Alnum9,
                Some(league_relay::SeatReasoningConfig {
                    effort: None,
                    budget_tokens: Some(256),
                    local_reasoning_budget_key: Some("custom_thinking_cap".to_owned()),
                    chat_template_kwargs: None,
                    exclude_from_transcript: false,
                }),
            ),
            make_local_seat(
                "Quarry",
                "custom/my-finetuned-model",
                ToolCallIdFormat::Alnum9,
                Some(league_relay::SeatReasoningConfig {
                    effort: None,
                    budget_tokens: Some(256),
                    local_reasoning_budget_key: Some("reasoning_budget_tokens".to_owned()),
                    chat_template_kwargs: None,
                    exclude_from_transcript: false,
                }),
            ),
        ];
        let tx_budget = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        must_ok(
            preflight_local_tool_templates_for_seats(
                &seats_budget_keys,
                &BTreeSet::from([0_usize, 1_usize]),
                &[EvalArm::On],
                CommunicationMode::Talk,
                None,
                &tx_budget,
                None,
            ),
            "budget key overrides must probe cleanly",
        );
        let bodies = must_ok(tx_budget.seen_bodies.lock(), "lock budget bodies");
        assert_eq!(bodies.len(), 4);
        for (idx, body) in bodies.iter().enumerate() {
            let parsed: serde_json::Value = must_ok(serde_json::from_str(body), "parse body");
            if idx < 2 {
                assert_eq!(parsed["custom_thinking_cap"], serde_json::json!(256));
                assert!(parsed.get("thinking_token_budget").is_none());
                assert!(parsed.get("reasoning_budget_tokens").is_none());
            } else {
                assert_eq!(parsed["reasoning_budget_tokens"], serde_json::json!(256));
                assert!(parsed.get("thinking_token_budget").is_none());
                assert!(parsed.get("custom_thinking_cap").is_none());
            }
        }

        // 5. Distinct `(tool_round_max_output_tokens, schema_commit_max_output_tokens)` values
        //    produce distinct `PreflightProbeKey` entries instead of collapsing in `seen_probes`.
        let mut seat_cap_a = make_local_seat(
            "Foundry",
            "mistralai/Mistral-Nemo-Base",
            ToolCallIdFormat::Auto,
            None,
        );
        let mut seat_cap_b = make_local_seat(
            "Quarry",
            "mistralai/Mistral-Nemo-Base",
            ToolCallIdFormat::Auto,
            None,
        );
        if let SeatBackend::Local(ref mut local) = seat_cap_a.backend {
            local.tool_round_max_output_tokens = Some(1024);
        }
        if let SeatBackend::Local(ref mut local) = seat_cap_b.backend {
            local.tool_round_max_output_tokens = Some(2048);
            local.schema_commit_max_output_tokens = Some(512);
        }
        let tx_caps = Recording9CharTransport {
            seen_tool_call_ids: std::sync::Mutex::new(Vec::new()),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        };
        must_ok(
            preflight_local_tool_templates_for_seats(
                &[seat_cap_a, seat_cap_b],
                &BTreeSet::from([0_usize, 1_usize]),
                &[EvalArm::On],
                CommunicationMode::Talk,
                None,
                &tx_caps,
                None,
            ),
            "distinct token-cap seats must probe cleanly",
        );
        assert_eq!(
            must_ok(tx_caps.seen_bodies.lock(), "lock cap bodies").len(),
            4
        );
    }

    #[test]
    fn schema_commit_rounds_persists_on_decision_and_omits_when_zero() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let run_root = std::env::temp_dir().join(format!(
            "ml_eval_schema_commit_diag_{}_{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&run_root);
        must_ok(fs::create_dir_all(run_root.join("relay")), "mkdir relay");
        must_ok(
            fs::create_dir_all(run_root.join("from-seat")),
            "mkdir from-seat",
        );

        let calls_path = run_root.join("relay/calls.jsonl");
        let rows = [
            call_log_row_for_test(
                "01",
                Round::Act,
                "Foundry",
                1,
                "TOOL_CALL",
                None,
                None,
                "r0",
            ),
            call_log_row_for_test(
                "01",
                Round::Act,
                "Foundry",
                1,
                "SCHEMA_COMMIT",
                None,
                None,
                "r1",
            ),
            call_log_row_for_test("01", Round::Act, "Foundry", 1, "OK", None, None, "r2"),
        ];
        must_ok(
            fs::write(
                &calls_path,
                format!("{}\n{}\n{}\n", rows[0], rows[1], rows[2]),
            ),
            "write calls",
        );

        let diag = must_ok(
            read_round_attempt_diagnostics(
                &run_root,
                &calls_path,
                0,
                "01",
                Round::Act,
                0,
                "Foundry",
                CommunicationMode::Talk,
            ),
            "read diag with SCHEMA_COMMIT",
        );
        assert_eq!(diag.schema_commit_rounds, 1);

        let from_seat = run_root.join("from-seat/day-01-act-Foundry.md");
        must_ok(
            fs::write(
                &from_seat,
                r#"{"messages":[],"market_actions":[],"bundle":{}}"#,
            ),
            "write from-seat",
        );
        let outcome = SeatOutcome::Delivered {
            attempts: 3,
            from_seat_path: from_seat,
            transcript_path: run_root.join("relay/seats/Foundry.jsonl"),
            calls_path,
            request_body_sha256: "req".to_owned(),
            reply_sha256: "ok".to_owned(),
        };
        let (_sub, rec) = must_ok(
            resolve_act_model_round(
                CommunicationMode::Talk,
                "g-sc",
                1,
                1,
                0,
                "Foundry",
                EvalArm::Control,
                false,
                Some(&outcome),
                diag,
                BTreeMap::new(),
                EvalActSubmission::default(),
                None,
                None,
                None,
            ),
            "resolve act with schema_commit",
        );
        assert_eq!(rec.schema_commit_recoveries, 1);
        let json_non_zero = must_ok(serde_json::to_string(&rec), "ser non-zero schema_commit");
        assert!(json_non_zero.contains("\"schema_commit_recoveries\":1"));

        let bot_rec = empty_clubbot_decision(
            CommunicationMode::Talk,
            "g-sc",
            1,
            1,
            Round::Act,
            1,
            "Quarry",
            EvalArm::Control,
            BTreeMap::new(),
            None,
        );
        assert_eq!(bot_rec.schema_commit_recoveries, 0);
        let json_zero = must_ok(serde_json::to_string(&bot_rec), "ser zero schema_commit");
        assert!(!json_zero.contains("schema_commit_recoveries"));

        let _ = fs::remove_dir_all(&run_root);
    }
}
