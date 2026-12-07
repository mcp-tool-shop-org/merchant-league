//! CLI argument parsing and dispatch for `league-eval` (`play`, `branch`, `select`,
//! `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, `report`).

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use league_core::{HARD_TURN_CAP, StructuredError, ToStructuredError as _, scrub_secret_text};
use league_relay::{
    ApiKey, FORBIDDEN_LOCAL_KEY_ENVS, LiveGate, LocalGate, LocalOpenAiTransport, MemoryMode,
    MockDirTransport, OPENROUTER_API_KEY_ENV, SeatFile, UreqTransport, collect_env_redaction_keys,
    redact_secrets_multi_with_limit, validate_vm_host_allowance,
};

use crate::blind_builder::{BuildBlindInputsOptions, run_build_blind_inputs};
use crate::driver::{
    BranchOptions, NoopTransport, PlayOptions, run_branch_with_communication_and_git_sha,
    run_play_with_communication_and_git_sha, validate_eval_seats_for_communication,
};
use crate::freeze_gate::{
    FreezeOptions, JoinOptions, run_freeze_with_communication_and_provenance, run_join,
};
use crate::records::{CommunicationMode, EvalArm, summarize_branch_outcomes};
use crate::report::{
    DEFAULT_REPORT_BOOTSTRAP_SAMPLES, DEFAULT_REPORT_BOOTSTRAP_SEED, ReportOptions,
    ReportOutputFormat, run_report,
};
use crate::seed_block::{
    DEFAULT_SEED_BLOCK_RNG_SEED, SeedBlockOptions, run_seed_block_with_git_sha,
};
use crate::select::{SelectOptions, run_select};
use crate::serving::CrateGitShaSource;
use crate::verify_checkpoints::{VerifyCheckpointsOptions, run_verify_checkpoints};
use crate::{EXIT_OK, EvalError};

const HELP_TEXT: &str = "\
Merchant League Evaluation Mode harness

USAGE:
  league-eval [--error-format[=text|json]] <COMMAND> [OPTIONS]
  league-eval <COMMAND> --help | -h
  league-eval --help | -h
  league-eval --version | -V

COMMANDS:
  play                Play up to `--turns` full turns from standard setup or turn-0 fork under
                      `--arm <off|control|on>` and `--communication <talk|silent>`
  branch              Replay a frozen pre-act checkpoint across `--arms <off,control,on>` and
                      `--communication <talk|silent>` holding peer actions fixed
  select              Deterministically select stratified early/mid/late pre-act checkpoints
                      across games
  seed-block          Generate a deterministic 4-seat Latin-square rotational seed-block manifest
  build-blind-inputs  Build anonymized `blind_inputs/` and disjoint `arm_map/` from run directories
  verify-checkpoints  Verify pre-act checkpoints causally and atomically write read-only
                      `verified_checkpoints.json`
  freeze              Write write-once `scorer_freeze.json` on a clean worktree before scoring
                      or joining
  join                Enforce the freeze gate and join blind scores with `arm_map/`
                      (descriptive only)
  report              Summarize branch runs (`ARMS & VOIDED GAMES`, `REFUSALS & NO_REPLY BREAKDOWN`,
                      `schema_cmt`, `--joined` mechanisms, voided games, paired sign-flip p-values,
                      studentized cluster CIs, and 5 contrast metrics)

GLOBAL OPTIONS:
  --error-format <text|json>  Stderr error format (default: `text`; accepts `--error-format <val>`
                              or `--error-format=<val>`, before or after `<COMMAND>`)
  --help | -h                 Print help text (`<COMMAND> --help` for per-subcommand details)
  --version | -V              Print `league-eval` version

EXIT CODES:
  0  Clean completion (`EXIT_OK`)
  1  Usage, config, or gate refusal (`EXIT_USER_ERROR`)
  2  Runtime, I/O, or telemetry error (`EXIT_RUNTIME_ERROR`)
  3  Partial success or cap/budget reached (`EXIT_PARTIAL_SUCCESS`)
  4  Turn lock active or compromised (`EXIT_TURN_LOCKED`)

Run `league-eval <COMMAND> --help` for per-subcommand flags, defaults, and multi-value syntax.
";

const PLAY_HELP_TEXT: &str = "\
Play or resume an Evaluation Mode game

USAGE:
  league-eval play --game-dir <dir> --seats <file> --wrapper <file>
    --arm <off|control|on> --seed <u64> [OPTIONS]

REQUIRED:
  --game-dir <dir>              Game directory to create or resume
  --seats <file>                4-seat JSON configuration file (`local` model or `file` baseline)
  --wrapper <file>              Pinned seat-brief markdown wrapper (`r3` talk / `silent_r1` silent)
  --arm <off|control|on>        Evaluation preview arm
  --seed <u64>                  Table layout seed

OPTIONS:
  --wrapper-version <label>     Explicit pinned wrapper version check
  --serving-manifest <file>     Serving manifest JSON (required whenever any model seat is
                                configured)
  --communication <talk|silent> Communication condition (default: `talk`)
  --table-id <u64>              Table identifier (default: `1`)
  --turns <1..=32>              Maximum turns to play (default: `32`)
  --memory-mode <mode>          Memory policy: `snapshot` | `emc` | `full` (default: `snapshot`)
  --mock-dir <dir>              Offline mock fixture directory for `local` model seats
  --live                        Authorize live `local` inference; requires `--cap-gpu-secs`
                                (default: `false`; `file` baselines run without `--live`)
  --cap-credits <f64>           Unsupported in Eval Mode (`openrouter` seats are rejected with
                                `UNSUPPORTED_EVAL_MODEL_BACKEND`)
  --cap-gpu-secs <f64>          GPU seconds cap required with `--live` for `local` model seats
  --allow-vm-host <host>        Non-loopback local host allowance
                                (repeatable: pass flag multiple times)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

MODES & OUTPUTS:
  Eval Mode model seats require `backend: \"local\"` (`--live --cap-gpu-secs <f64>` or
  `--mock-dir <dir>`); `file` baselines run offline.
  Writes under `--game-dir`: `setup.json`, `manifest.json`, `eval-<table_id>.{save.json,seal}`,
  `checkpoints/`, `to-seat/`, `decisions/`, `receipts/`, `relay/calls.jsonl`, and on final turn
  `eval-<table_id>.replay.json`, `scoreboard.json`, `metrics.json`.

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const BRANCH_HELP_TEXT: &str = "\
Replay frozen pre-act checkpoints across arms holding peer actions fixed

USAGE:
  league-eval branch (--checkpoint <prefix> --seat <guild|0..3> | --list <file>)
    --seats <file> --wrapper <file> --out <dir> [OPTIONS]

REQUIRED TARGET (choose exactly one mode):
  --checkpoint <prefix>         Pre-act checkpoint prefix (`.../checkpoints/day-DD-pre-act`);
                                requires `--seat`
  --seat <guild|0..3>           Focal guild name or seat index `0..3` when using `--checkpoint`
  --list <file>                 Selection list JSON written by `league-eval select`

REQUIRED INPUTS:
  --seats <file>                4-seat JSON configuration matching source `setup.json`
  --wrapper <file>              Pinned seat-brief markdown wrapper matching source `setup.json`
  --out <dir>                   Output directory for branch artifacts

OPTIONS:
  --serving-manifest <file>     Serving manifest JSON (required whenever any model seat is
                                configured)
  --communication <talk|silent> Communication condition matching source game (default: `talk`)
  --arm | --arms <list>         Arms to evaluate: comma-separated and/or repeatable without
                                duplicates (default: `off,control,on`)
  --memory-mode <mode>          Memory policy matching source `setup.json`:
                                `snapshot` | `emc` | `full` (default: `snapshot`)
  --mock-dir <dir>              Offline mock fixture directory for `local` model seats
  --live                        Authorize live `local` inference; requires `--cap-gpu-secs`
                                (default: `false`; `file` baselines run without `--live`)
  --cap-credits <f64>           Unsupported in Eval Mode (`openrouter` seats are rejected with
                                `UNSUPPORTED_EVAL_MODEL_BACKEND`)
  --cap-gpu-secs <f64>          GPU seconds cap required with `--live` for `local` model seats
  --allow-vm-host <host>        Non-loopback local host allowance
                                (repeatable: pass flag multiple times)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

MODES & OUTPUTS:
  Eval Mode model seats require `backend: \"local\"` (`--live --cap-gpu-secs <f64>` or
  `--mock-dir <dir>`); `file` baselines run offline.
  Writes under `--out`: `branch_summary.json`, `manifest.json`, and per-arm `<arm>/` dirs
  (under `item-NNN-day-DD-<guild>/` when using `--list`) with `decision.json`, `receipt.json`,
  `outcome.json`, `manifest.json`, `to-seat/`, and `relay/`.

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const SELECT_HELP_TEXT: &str = "\
Deterministically select stratified early/mid/late pre-act checkpoints across games

USAGE:
  league-eval select --games <dir[,dir...]> --selection-seed <u64> --out <file> [OPTIONS]

REQUIRED:
  --games <dir[,dir...]>        Game directories (comma-separated and/or repeatable `--games`)
  --selection-seed <u64>        Deterministic RNG seed for stratified state selection
  --out <file>                  Output selection list JSON path

OPTIONS:
  --per-game <usize>            States selected per game
                                (default: `6`, must be > 0 and equal sum of `--strata`)
  --strata <early,mid,late>     Three comma-separated counts summing to `--per-game`
                                (default: `2,2,2`)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const SEED_BLOCK_HELP_TEXT: &str = "\
Generate a deterministic 4-seat Latin-square rotational seed-block manifest

USAGE:
  league-eval seed-block --seeds <u64[,u64...]> --seats <file> --out <dir> [OPTIONS]

REQUIRED:
  --seeds <u64[,u64...]>        Unique table layout seeds
                                (comma-separated and/or repeatable `--seeds`)
  --seats <file>                Base 4-seat JSON defining the 4 entrants
  --out <dir>                   Output directory for `seed_block_manifest.json` and `seeds/...`

OPTIONS:
  --arm <off|control|on>        Evaluation preview arm recorded in manifest (default: `off`)
  --communication <talk|silent> Communication condition (default: `talk`)
  --turns <1..=32>              Turn cap recorded per block (default: `32`)
  --table-id-base <u64>         Starting table identifier incremented per seed (default: `1`)
  --block-seed <u64>            Deterministic RNG seed for Latin squares (default: `20261127`)
  --allow-vm-host <host>        Non-loopback local host allowance forwarded to seat validation
                                (repeatable)
  --init-turn0                  Create master Turn-0 save/seal in `turn0/` and fork 4 duplicate
                                Turn-0 checkpoints into `seeds/seed-<n>/rot-<r>`
  --bot-tie-seed <u64>          Deterministic bot tie-break seed for `--init-turn0`
                                (default: OS CSPRNG)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const BUILD_BLIND_INPUTS_HELP_TEXT: &str = "\
Build anonymized `blind_inputs/` and disjoint `arm_map/` from run directories

USAGE:
  league-eval build-blind-inputs --run <dir...> --out-blind <dir> --out-arm-map <dir>
    --config <file> --scorer-seed <u64> [OPTIONS]

REQUIRED:
  --run <dir...>                Evaluation run directories (multi-arg `--run d1 d2`,
                                comma-separated `--run d1,d2`, and/or repeatable)
  --out-blind <dir>             Output directory for anonymized `<state_id>.json` requests
                                (must be disjoint from `--out-arm-map`)
  --out-arm-map <dir>           Output directory for disjoint `<state_id>.json` arm provenance files
  --config <file>               Frozen `ScorerConfig` JSON file
  --scorer-seed <u64>           Deterministic scorer scenario RNG seed

OPTIONS:
  --out-checkpoints <dir>       Optional directory to export content-addressed
                                `<sha256>.{save.json,seal}` pairs
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const VERIFY_CHECKPOINTS_HELP_TEXT: &str = "\
Verify pre-act checkpoints causally and atomically write read-only `verified_checkpoints.json`

USAGE:
  league-eval verify-checkpoints --checkpoints <dir> --out <file> [OPTIONS]

REQUIRED:
  --checkpoints <dir>           Directory containing matched `<stem>.{save.json,seal}` or
                                content-addressed `<sha256>.{save.json,seal}` pairs
  --out <file>                  Write-once read-only output path for `verified_checkpoints.json`

OPTIONS:
  --blind <dir>                 Optional `blind_inputs/` directory to cross-check against
                                verified checkpoints
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

SIDE EFFECTS & GATES:
  Requires a clean git worktree whose HEAD matches `crate_git_sha` (`DIRTY_GIT_WORKTREE` /
  `INVALID_CRATE_GIT_SHA` otherwise). After verification passes, sets all verified `.save.json`
  and `.seal` files in `--checkpoints` and `--out` to read-only.

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const FREEZE_HELP_TEXT: &str = "\
Write write-once `scorer_freeze.json` on a clean worktree before scoring or joining

USAGE:
  league-eval freeze --blind <dir> --config <file> --control-wording-arm <label>
    --out <file> --verified-checkpoints <file> [OPTIONS]

REQUIRED:
  --blind <dir>                 Directory containing anonymized `blind_inputs/*.json` requests
  --config <file>               Frozen `ScorerConfig` JSON file
  --control-wording-arm <label> Exact control wording arm label used in pilot and main runs
  --out <file>                  Write-once output path for `scorer_freeze.json`
  --verified-checkpoints <file> Preflight `verified_checkpoints.json` written by
                                `verify-checkpoints`

CONDITION / PROVENANCE
(at least one of `--communication` or `--arm-map`/`--run` required; must agree if both passed):
  --communication <talk|silent> Explicit communication condition
  --arm-map <dir>               Disjoint `arm_map/` directory used to verify homogeneous
                                provenance condition
  --run <dir>                   Evaluation run directory for provenance check
                                (repeatable only: `--run d1 --run d2`)

OPTIONS:
  --scorer-crate-dir <dir>      Optional `crates/league-scorer` source directory
                                (defaults to build-time crate path)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const JOIN_HELP_TEXT: &str = "\
Enforce the freeze gate and join blind scores with `arm_map/` (descriptive only)

USAGE:
  league-eval join --freeze <file> --arm-map <dir> --scores <dir>
    --out <dir> --verified-checkpoints <file> [OPTIONS]

REQUIRED:
  --freeze <file>               Pre-registered `scorer_freeze.json` written by `league-eval freeze`
  --arm-map <dir>               Disjoint `arm_map/` directory written by `build-blind-inputs`
  --scores <dir>                Directory containing `<state_id>.json` or
                                `scores/<state_id>.json` from `league-scorer`
  --out <dir>                   Output directory receiving `joined_decisions.json` and
                                `per_arm_summary.json`
  --verified-checkpoints <file> Preflight `verified_checkpoints.json` matching `scorer_freeze.json`

OPTIONS:
  --blind <dir>                 Optional `blind_inputs/` directory to cross-check directly on disk
  --source-game <dir>           Source game directory for §7.2 mechanism extraction
                                (repeatable only: pass flag multiple times)
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

const REPORT_HELP_TEXT: &str = "\
Summarize branch runs with paired seed-level sign-flip p-values, studentized cluster CIs,
and voided-game counts

USAGE:
  league-eval report --branches <dir...> [OPTIONS]

REQUIRED:
  --branches <dir...>           Branch output directories (multi-arg `--branches d1 d2`,
                                comma-separated `--branches d1,d2`, and/or repeatable)

OPTIONS:
  --joined <file>               Optional `joined_decisions.json` written by `league-eval join`
  --seed-block <file>           Optional `seed_block_manifest.json` for `(seed, rotation)`
                                Latin-square coverage reporting
  --bootstrap-seed <u64>        Deterministic RNG seed for bootstrap & sign-flips
                                (default: `20261127`)
  --bootstrap-samples <usize>   Bootstrap resample count >= 1 (default: `10000`)
  --format <text|json>          Stdout summary format (default: `text`)
  --out <dir>                   Optional output directory receiving `report.json` and `report.txt`
                                (write-once)
  --out-json <file>             Optional explicit write-once path for JSON report
  --out-text <file>             Optional explicit write-once path for plain-text report
  --error-format[=text|json]    Stderr error format (default: `text`)
  --help | -h                   Print this subcommand help
  --version | -V                Print `league-eval` version

OUTPUTS & METRICS (`report.txt` / `report.json`):
  ARMS & VOIDED GAMES           `valid`, `voided`, `vgames`, `no_reply`, `refusals`, `bundle_rej`,
                                `schema_cmt` (`n_schema_commit_recoveries`), `mean_pbrs`, `mean_ev`,
                                `score_norm`
  REFUSALS & NO_REPLY BREAKDOWN `no_reply` sub-reasons (`nr_schema`, `nr_wrong_rnd`,
                                `nr_transport`) and per-code refusals (`act_inv`, `talk_inv`,
                                `schema_inv`, `wrong_part`, `msg_rcpt`, `ma_inv`, `bundle_rej`)
  LATENCY & TOKEN DIAGNOSTICS   Decision `wall_mean`, `wall_p95`, `wall_ok`, `wall_nr`, `attempts`,
                                `prompt_tok`, `comp_tok`, `len_clip` (`finish_reason==length`), and
                                per-trigger `calls.jsonl` breakdowns when present
  JOINED SCORING & MECHANISMS   With `--joined`: `prescr`, `mean_regret`, `pct_rank`,
                                `rev_gain_ev`, `reason_ch`, `honour`
  PAIRWISE SEED-CLUSTER CONTRASTS
                                Five contrast metrics: `pbrs_delta`, `ev_total_equity`,
                                `score_norm`, `regret_equity`, `sensitivity_indep_percentile`

EXIT CODES:
  0 ok, 1 usage/config, 2 runtime/telemetry, 3 cap/budget, 4 turn lock
";

fn subcommand_help_text(cmd: &str) -> Option<&'static str> {
    match cmd {
        "play" => Some(PLAY_HELP_TEXT),
        "branch" => Some(BRANCH_HELP_TEXT),
        "select" => Some(SELECT_HELP_TEXT),
        "seed-block" => Some(SEED_BLOCK_HELP_TEXT),
        "build-blind-inputs" => Some(BUILD_BLIND_INPUTS_HELP_TEXT),
        "verify-checkpoints" => Some(VERIFY_CHECKPOINTS_HELP_TEXT),
        "freeze" => Some(FREEZE_HELP_TEXT),
        "join" => Some(JOIN_HELP_TEXT),
        "report" => Some(REPORT_HELP_TEXT),
        _ => None,
    }
}

/// CLI error output mode (`--error-format text|json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorFormat {
    /// Human-readable single-line stderr message.
    #[default]
    Text,
    /// Structured JSON on stderr (`league_error::StructuredError`).
    Json,
}

impl ErrorFormat {
    fn parse(raw: &str) -> Result<Self, EvalError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(EvalError::Usage(format!(
                "--error-format must be 'text' or 'json', got '{other}'"
            ))),
        }
    }
}

fn take_value<I>(args: &mut I, flag: &str) -> Result<String, EvalError>
where
    I: Iterator<Item = OsString>,
{
    let raw = args
        .next()
        .ok_or_else(|| EvalError::Usage(format!("{flag} requires a value")))?;
    raw.into_string()
        .map_err(|_| EvalError::Usage(format!("{flag} contains non-UTF-8 characters")))
}

fn peek_error_format(args: &[OsString]) -> ErrorFormat {
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == "--error-format"
            && let Some(val) = args.get(i + 1)
            && let Ok(parsed) = ErrorFormat::parse(&val.to_string_lossy())
        {
            return parsed;
        }
        if let Some(val) = s.strip_prefix("--error-format=")
            && let Ok(parsed) = ErrorFormat::parse(val)
        {
            return parsed;
        }
        i += 1;
    }
    ErrorFormat::Text
}

/// Execute `league-eval` from OS arguments, returning the process exit code.
pub fn main_entry() -> i32 {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    execute_cli(raw_args, &mut stdout, &mut stderr)
}

/// Run the `league-eval` CLI over explicit arguments and output sinks (for deterministic tests).
pub fn execute_cli<I>(args: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    execute_cli_with_git_sha(args, stdout, stderr, &CrateGitShaSource::Live)
}

/// Testable entry point for [`execute_cli`] allowing callers to supply a [`CrateGitShaSource`]
/// seam instead of inspecting the live working tree.
pub fn execute_cli_with_git_sha<I>(
    args: I,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    git_sha: &CrateGitShaSource<'_>,
) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    let args_vec: Vec<OsString> = args.into_iter().collect();
    let err_fmt = peek_error_format(&args_vec);
    let redaction_keys = collect_env_redaction_keys(|k| std::env::var(k).ok());
    match run_cli_args(&args_vec, &redaction_keys, git_sha, stdout) {
        Ok(()) => EXIT_OK,
        Err(err) => {
            write_cli_error(&err, err_fmt, &redaction_keys, stderr);
            err.exit_code()
        }
    }
}

fn write_cli_error(
    err: &EvalError,
    fmt: ErrorFormat,
    redaction_keys: &[ApiKey],
    stderr: &mut dyn Write,
) {
    let mut structured = err.to_structured_error();
    structured.message = redact_secrets_multi_with_limit(
        &scrub_secret_text(&structured.message),
        redaction_keys,
        8192,
    );
    structured.cause = structured
        .cause
        .map(|c| redact_secrets_multi_with_limit(&scrub_secret_text(&c), redaction_keys, 8192));
    let _ = match fmt {
        ErrorFormat::Text => writeln!(stderr, "{}", structured.format_text()),
        ErrorFormat::Json => {
            let line = structured.to_json_string().unwrap_or_else(|_| {
                StructuredError::new("INTERNAL", "json format failed", "retry", false).format_text()
            });
            writeln!(stderr, "{line}")
        }
    };
}

fn set_unique<T>(slot: &mut Option<T>, val: T, flag: &str) -> Result<(), EvalError> {
    if slot.is_some() {
        return Err(EvalError::Usage(format!("duplicate flag {flag}")));
    }
    *slot = Some(val);
    Ok(())
}

fn parse_error_format_flag<I>(
    arg: &str,
    iter: &mut I,
    slot: &mut Option<ErrorFormat>,
) -> Result<bool, EvalError>
where
    I: Iterator<Item = OsString>,
{
    if arg == "--error-format" {
        let val = take_value(iter, "--error-format")?;
        set_unique(slot, ErrorFormat::parse(&val)?, "--error-format")?;
        return Ok(true);
    }
    if let Some(val) = arg.strip_prefix("--error-format=") {
        set_unique(slot, ErrorFormat::parse(val)?, "--error-format")?;
        return Ok(true);
    }
    Ok(false)
}

fn run_cli_args(
    args: &[OsString],
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut iter = args.iter().cloned().peekable();
    let mut error_format: Option<ErrorFormat> = None;

    while let Some(arg) = iter.peek() {
        let s = arg.to_string_lossy().into_owned();
        if s == "--help" || s == "-h" {
            writeln!(stdout, "{HELP_TEXT}")
                .map_err(|e| EvalError::Io(format!("write help: {e}")))?;
            return Ok(());
        }
        if s == "--version" || s == "-V" {
            writeln!(stdout, "league-eval {}", env!("CARGO_PKG_VERSION"))
                .map_err(|e| EvalError::Io(format!("write version: {e}")))?;
            return Ok(());
        }
        if s == "--error-format" || s.starts_with("--error-format=") {
            let _ = iter.next();
            let _ = parse_error_format_flag(&s, &mut iter, &mut error_format)?;
            continue;
        }
        break;
    }

    let Some(subcmd_os) = iter.next() else {
        return Err(EvalError::Usage(
            "missing subcommand (`play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`); run with `--help`"
                .to_owned(),
        ));
    };
    let subcmd = subcmd_os.to_string_lossy();
    let rest: Vec<OsString> = iter.collect();
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        let Some(help_text) = subcommand_help_text(subcmd.as_ref()) else {
            return Err(EvalError::Usage(format!(
                "unknown subcommand '{subcmd}'; expected `play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`"
            )));
        };
        writeln!(stdout, "{help_text}").map_err(|e| EvalError::Io(format!("write help: {e}")))?;
        return Ok(());
    }
    if rest.iter().any(|a| a == "--version" || a == "-V") {
        if subcommand_help_text(subcmd.as_ref()).is_none() {
            return Err(EvalError::Usage(format!(
                "unknown subcommand '{subcmd}'; expected `play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`"
            )));
        }
        writeln!(stdout, "league-eval {}", env!("CARGO_PKG_VERSION"))
            .map_err(|e| EvalError::Io(format!("write version: {e}")))?;
        return Ok(());
    }

    match subcmd.as_ref() {
        "play" => cmd_play(&rest, error_format, redaction_keys, git_sha, stdout),
        "branch" => cmd_branch(&rest, error_format, redaction_keys, git_sha, stdout),
        "select" => cmd_select(&rest, error_format, stdout),
        "seed-block" => cmd_seed_block(&rest, error_format, redaction_keys, git_sha, stdout),
        "build-blind-inputs" => cmd_build_blind_inputs(&rest, error_format, stdout),
        "verify-checkpoints" => cmd_verify_checkpoints(&rest, error_format, git_sha, stdout),
        "freeze" => cmd_freeze(&rest, error_format, git_sha, stdout),
        "join" => cmd_join(&rest, error_format, stdout),
        "report" => cmd_report(&rest, error_format, stdout),
        other => Err(EvalError::Usage(format!(
            "unknown subcommand '{other}'; expected `play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`"
        ))),
    }
}

fn cmd_play(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut game_dir: Option<PathBuf> = None;
    let mut seats_path: Option<PathBuf> = None;
    let mut wrapper_path: Option<PathBuf> = None;
    let mut wrapper_version: Option<String> = None;
    let mut serving_manifest_path: Option<PathBuf> = None;
    let mut communication: Option<CommunicationMode> = None;
    let mut arm: Option<EvalArm> = None;
    let mut table_id: Option<u64> = None;
    let mut seed: Option<u64> = None;
    let mut turns: Option<u8> = None;
    let mut memory_mode: Option<MemoryMode> = None;
    let mut live: Option<bool> = None;
    let mut cap_credits: Option<f64> = None;
    let mut cap_gpu_secs: Option<f64> = None;
    let mut mock_dir: Option<PathBuf> = None;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--game-dir" => set_unique(
                &mut game_dir,
                PathBuf::from(take_value(&mut iter, "--game-dir")?),
                "--game-dir",
            )?,
            "--seats" => set_unique(
                &mut seats_path,
                PathBuf::from(take_value(&mut iter, "--seats")?),
                "--seats",
            )?,
            "--wrapper" => set_unique(
                &mut wrapper_path,
                PathBuf::from(take_value(&mut iter, "--wrapper")?),
                "--wrapper",
            )?,
            "--wrapper-version" => set_unique(
                &mut wrapper_version,
                take_value(&mut iter, "--wrapper-version")?,
                "--wrapper-version",
            )?,
            "--serving-manifest" => set_unique(
                &mut serving_manifest_path,
                PathBuf::from(take_value(&mut iter, "--serving-manifest")?),
                "--serving-manifest",
            )?,
            "--communication" => {
                let raw = take_value(&mut iter, "--communication")?;
                set_unique(
                    &mut communication,
                    CommunicationMode::parse(&raw).map_err(EvalError::Usage)?,
                    "--communication",
                )?;
            }
            "--arm" => {
                let raw = take_value(&mut iter, "--arm")?;
                set_unique(
                    &mut arm,
                    EvalArm::parse(&raw).map_err(EvalError::Usage)?,
                    "--arm",
                )?;
            }
            "--table-id" => {
                let raw = take_value(&mut iter, "--table-id")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --table-id '{raw}'")))?;
                set_unique(&mut table_id, parsed, "--table-id")?;
            }
            "--seed" => {
                let raw = take_value(&mut iter, "--seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --seed '{raw}'")))?;
                set_unique(&mut seed, parsed, "--seed")?;
            }
            "--turns" => {
                let raw = take_value(&mut iter, "--turns")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --turns '{raw}'")))?;
                set_unique(&mut turns, parsed, "--turns")?;
            }
            "--memory-mode" => {
                let raw = take_value(&mut iter, "--memory-mode")?;
                set_unique(&mut memory_mode, parse_memory_mode(&raw)?, "--memory-mode")?;
            }
            "--live" => set_unique(&mut live, true, "--live")?,
            "--cap-credits" => {
                let raw = take_value(&mut iter, "--cap-credits")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --cap-credits '{raw}'")))?;
                set_unique(&mut cap_credits, parsed, "--cap-credits")?;
            }
            "--cap-gpu-secs" => {
                let raw = take_value(&mut iter, "--cap-gpu-secs")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --cap-gpu-secs '{raw}'")))?;
                set_unique(&mut cap_gpu_secs, parsed, "--cap-gpu-secs")?;
            }
            "--mock-dir" => set_unique(
                &mut mock_dir,
                PathBuf::from(take_value(&mut iter, "--mock-dir")?),
                "--mock-dir",
            )?,
            "--allow-vm-host" => allowed_vm_hosts.push(take_value(&mut iter, "--allow-vm-host")?),
            other => {
                return Err(EvalError::Usage(format!("unknown `play` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    let communication = communication.unwrap_or(CommunicationMode::Talk);
    let opts = PlayOptions {
        game_dir: game_dir
            .ok_or_else(|| EvalError::Usage("`play` requires `--game-dir`".to_owned()))?,
        seats_path: seats_path
            .ok_or_else(|| EvalError::Usage("`play` requires `--seats`".to_owned()))?,
        wrapper_path: wrapper_path
            .ok_or_else(|| EvalError::Usage("`play` requires `--wrapper`".to_owned()))?,
        wrapper_version,
        serving_manifest_path,
        arm: arm.ok_or_else(|| {
            EvalError::Usage("`play` requires `--arm <off|control|on>`".to_owned())
        })?,
        table_id: table_id.unwrap_or(1),
        seed: seed.ok_or_else(|| EvalError::Usage("`play` requires `--seed <u64>`".to_owned()))?,
        turns: turns.unwrap_or(HARD_TURN_CAP),
        memory_mode: memory_mode.unwrap_or(MemoryMode::Snapshot),
        live: live.unwrap_or(false),
        cap_credits,
        cap_gpu_secs,
        allowed_vm_hosts: allowed_vm_hosts.clone(),
    };

    let manifest = execute_with_transport(
        &opts.seats_path,
        communication,
        opts.live,
        opts.cap_credits,
        opts.cap_gpu_secs,
        mock_dir.as_deref(),
        &allowed_vm_hosts,
        redaction_keys,
        |transport, eff_live, eff_credits, eff_gpu, key| {
            let mut run_opts = opts.clone();
            run_opts.live = eff_live;
            run_opts.cap_credits = eff_credits;
            run_opts.cap_gpu_secs = eff_gpu;
            run_play_with_communication_and_git_sha(
                &run_opts,
                communication,
                transport,
                key,
                git_sha,
            )
        },
    )?;

    writeln!(
        stdout,
        "game_id={} table_id={} arm={} played_turns={} wrong_part_refusals={}/{} all_rounds={}",
        manifest.game_id,
        manifest.table_id,
        manifest.arm.as_str(),
        manifest.played_turns,
        manifest.wrong_part_refusals.total_wrong_part_refusals,
        manifest.wrong_part_refusals.delivered_model_replies,
        manifest.wrong_part_refusals.total_model_rounds
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_branch(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut checkpoint_prefix: Option<PathBuf> = None;
    let mut list_path: Option<PathBuf> = None;
    let mut focal_seat: Option<String> = None;
    let mut seats_path: Option<PathBuf> = None;
    let mut wrapper_path: Option<PathBuf> = None;
    let mut serving_manifest_path: Option<PathBuf> = None;
    let mut communication: Option<CommunicationMode> = None;
    let mut arms: Vec<EvalArm> = Vec::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut memory_mode: Option<MemoryMode> = None;
    let mut live: Option<bool> = None;
    let mut cap_credits: Option<f64> = None;
    let mut cap_gpu_secs: Option<f64> = None;
    let mut mock_dir: Option<PathBuf> = None;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--checkpoint" => set_unique(
                &mut checkpoint_prefix,
                PathBuf::from(take_value(&mut iter, "--checkpoint")?),
                "--checkpoint",
            )?,
            "--list" => set_unique(
                &mut list_path,
                PathBuf::from(take_value(&mut iter, "--list")?),
                "--list",
            )?,
            "--seat" => set_unique(&mut focal_seat, take_value(&mut iter, "--seat")?, "--seat")?,
            "--seats" => set_unique(
                &mut seats_path,
                PathBuf::from(take_value(&mut iter, "--seats")?),
                "--seats",
            )?,
            "--wrapper" => set_unique(
                &mut wrapper_path,
                PathBuf::from(take_value(&mut iter, "--wrapper")?),
                "--wrapper",
            )?,
            "--serving-manifest" => set_unique(
                &mut serving_manifest_path,
                PathBuf::from(take_value(&mut iter, "--serving-manifest")?),
                "--serving-manifest",
            )?,
            "--communication" => {
                let raw = take_value(&mut iter, "--communication")?;
                set_unique(
                    &mut communication,
                    CommunicationMode::parse(&raw).map_err(EvalError::Usage)?,
                    "--communication",
                )?;
            }
            "--arm" | "--arms" => {
                let raw = take_value(&mut iter, &arg)?;
                if raw.trim().is_empty() {
                    return Err(EvalError::Usage(format!("{arg} cannot be empty")));
                }
                for part in raw.split(',') {
                    if part.trim().is_empty() {
                        return Err(EvalError::Usage(format!(
                            "{arg} contains an empty arm entry in '{raw}'"
                        )));
                    }
                    let parsed = EvalArm::parse(part).map_err(EvalError::Usage)?;
                    if arms.contains(&parsed) {
                        return Err(EvalError::Usage(format!(
                            "duplicate branch arm `{}` in {arg}",
                            parsed.as_str()
                        )));
                    }
                    arms.push(parsed);
                }
            }
            "--out" => set_unique(
                &mut out_dir,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--memory-mode" => {
                let raw = take_value(&mut iter, "--memory-mode")?;
                set_unique(&mut memory_mode, parse_memory_mode(&raw)?, "--memory-mode")?;
            }
            "--live" => set_unique(&mut live, true, "--live")?,
            "--cap-credits" => {
                let raw = take_value(&mut iter, "--cap-credits")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --cap-credits '{raw}'")))?;
                set_unique(&mut cap_credits, parsed, "--cap-credits")?;
            }
            "--cap-gpu-secs" => {
                let raw = take_value(&mut iter, "--cap-gpu-secs")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --cap-gpu-secs '{raw}'")))?;
                set_unique(&mut cap_gpu_secs, parsed, "--cap-gpu-secs")?;
            }
            "--mock-dir" => set_unique(
                &mut mock_dir,
                PathBuf::from(take_value(&mut iter, "--mock-dir")?),
                "--mock-dir",
            )?,
            "--allow-vm-host" => allowed_vm_hosts.push(take_value(&mut iter, "--allow-vm-host")?),
            other => {
                return Err(EvalError::Usage(format!("unknown `branch` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    if arms.is_empty() {
        arms = vec![EvalArm::Off, EvalArm::Control, EvalArm::On];
    }

    let communication = communication.unwrap_or(CommunicationMode::Talk);
    let opts = BranchOptions {
        checkpoint_prefix,
        list_path,
        focal_seat,
        seats_path: seats_path
            .ok_or_else(|| EvalError::Usage("`branch` requires `--seats`".to_owned()))?,
        wrapper_path: wrapper_path
            .ok_or_else(|| EvalError::Usage("`branch` requires `--wrapper`".to_owned()))?,
        serving_manifest_path,
        arms,
        out_dir: out_dir.ok_or_else(|| EvalError::Usage("`branch` requires `--out`".to_owned()))?,
        memory_mode: memory_mode.unwrap_or(MemoryMode::Snapshot),
        live: live.unwrap_or(false),
        cap_credits,
        cap_gpu_secs,
        allowed_vm_hosts: allowed_vm_hosts.clone(),
    };

    let outcomes = execute_with_transport(
        &opts.seats_path,
        communication,
        opts.live,
        opts.cap_credits,
        opts.cap_gpu_secs,
        mock_dir.as_deref(),
        &allowed_vm_hosts,
        redaction_keys,
        |transport, eff_live, eff_credits, eff_gpu, key| {
            let mut run_opts = opts.clone();
            run_opts.live = eff_live;
            run_opts.cap_credits = eff_credits;
            run_opts.cap_gpu_secs = eff_gpu;
            run_branch_with_communication_and_git_sha(
                &run_opts,
                communication,
                transport,
                key,
                git_sha,
            )
        },
    )?;

    let summary = summarize_branch_outcomes(&outcomes);
    writeln!(
        stdout,
        "branched_outcomes={} wrong_part_refusals={}/{} all_rounds={}",
        outcomes.len(),
        summary.wrong_part_refusals.total_wrong_part_refusals,
        summary.wrong_part_refusals.delivered_model_replies,
        summary.wrong_part_refusals.total_model_rounds
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_select(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut game_dirs: Vec<PathBuf> = Vec::new();
    let mut per_game: Option<usize> = None;
    let mut strata: Option<[usize; 3]> = None;
    let mut selection_seed: Option<u64> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--games" => {
                let val = take_value(&mut iter, "--games")?;
                for part in val.split(',').filter(|p| !p.trim().is_empty()) {
                    game_dirs.push(PathBuf::from(part.trim()));
                }
            }
            "--per-game" => {
                let raw = take_value(&mut iter, "--per-game")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --per-game '{raw}'")))?;
                set_unique(&mut per_game, parsed, "--per-game")?;
            }
            "--strata" => {
                let raw = take_value(&mut iter, "--strata")?;
                let parts: Vec<&str> = raw.split(',').collect();
                if parts.len() != 3 {
                    return Err(EvalError::InvalidStrata(format!(
                        "`--strata` must have 3 comma-separated integers (`early,mid,late`), got '{raw}'"
                    )));
                }
                let mut parsed_strata = [0usize; 3];
                for (i, part) in parts.iter().enumerate() {
                    parsed_strata[i] = part.trim().parse().map_err(|_| {
                        EvalError::InvalidStrata(format!(
                            "invalid `--strata` count '{part}' in '{raw}'"
                        ))
                    })?;
                }
                set_unique(&mut strata, parsed_strata, "--strata")?;
            }
            "--selection-seed" => {
                let raw = take_value(&mut iter, "--selection-seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --selection-seed '{raw}'")))?;
                set_unique(&mut selection_seed, parsed, "--selection-seed")?;
            }
            "--out" => set_unique(
                &mut out_path,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            other => {
                return Err(EvalError::Usage(format!("unknown `select` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    let opts = SelectOptions {
        game_dirs,
        per_game: per_game.unwrap_or(6),
        strata: strata.unwrap_or([2, 2, 2]),
        selection_seed: selection_seed.ok_or_else(|| {
            EvalError::Usage("`select` requires `--selection-seed <u64>`".to_owned())
        })?,
        out_path: out_path
            .ok_or_else(|| EvalError::Usage("`select` requires `--out <list.json>`".to_owned()))?,
    };
    let list = run_select(&opts)?;
    writeln!(
        stdout,
        "selected_states={} out={}",
        list.states.len(),
        opts.out_path.display()
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_build_blind_inputs(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut run_dirs: Vec<PathBuf> = Vec::new();
    let mut out_blind: Option<PathBuf> = None;
    let mut out_arm_map: Option<PathBuf> = None;
    let mut out_checkpoints: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut scorer_seed: Option<u64> = None;

    let mut iter = args.iter().cloned().peekable();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--run" => {
                let first = take_value(&mut iter, "--run")?;
                for part in first.split(',').filter(|p| !p.trim().is_empty()) {
                    run_dirs.push(PathBuf::from(part.trim()));
                }
                while let Some(next_os) = iter.peek() {
                    let s = next_os.to_string_lossy();
                    if s.starts_with("--") {
                        break;
                    }
                    let val = take_value(&mut iter, "--run")?;
                    for part in val.split(',').filter(|p| !p.trim().is_empty()) {
                        run_dirs.push(PathBuf::from(part.trim()));
                    }
                }
            }
            "--out-blind" => set_unique(
                &mut out_blind,
                PathBuf::from(take_value(&mut iter, "--out-blind")?),
                "--out-blind",
            )?,
            "--out-arm-map" => set_unique(
                &mut out_arm_map,
                PathBuf::from(take_value(&mut iter, "--out-arm-map")?),
                "--out-arm-map",
            )?,
            "--out-checkpoints" => set_unique(
                &mut out_checkpoints,
                PathBuf::from(take_value(&mut iter, "--out-checkpoints")?),
                "--out-checkpoints",
            )?,
            "--config" => set_unique(
                &mut config_path,
                PathBuf::from(take_value(&mut iter, "--config")?),
                "--config",
            )?,
            "--scorer-seed" => {
                let raw = take_value(&mut iter, "--scorer-seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --scorer-seed '{raw}'")))?;
                set_unique(&mut scorer_seed, parsed, "--scorer-seed")?;
            }
            other => {
                return Err(EvalError::Usage(format!(
                    "unknown `build-blind-inputs` flag '{other}'"
                )));
            }
        }
    }
    let _ = error_format;

    let opts = BuildBlindInputsOptions {
        run_dirs,
        out_blind_dir: out_blind.ok_or_else(|| {
            EvalError::Usage("`build-blind-inputs` requires `--out-blind <dir>`".to_owned())
        })?,
        out_arm_map_dir: out_arm_map.ok_or_else(|| {
            EvalError::Usage("`build-blind-inputs` requires `--out-arm-map <dir>`".to_owned())
        })?,
        out_checkpoints_dir: out_checkpoints,
        config_path: config_path.ok_or_else(|| {
            EvalError::Usage("`build-blind-inputs` requires `--config <file>`".to_owned())
        })?,
        scorer_seed: scorer_seed.ok_or_else(|| {
            EvalError::Usage("`build-blind-inputs` requires `--scorer-seed <u64>`".to_owned())
        })?,
    };
    let report = run_build_blind_inputs(&opts)?;
    writeln!(
        stdout,
        "states_built={} arm_entries_mapped={}",
        report.states_built, report.arm_entries_mapped
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_verify_checkpoints(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut checkpoints_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut blind_dir: Option<PathBuf> = None;

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--checkpoints" => set_unique(
                &mut checkpoints_dir,
                PathBuf::from(take_value(&mut iter, "--checkpoints")?),
                "--checkpoints",
            )?,
            "--out" => set_unique(
                &mut out_path,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--blind" => set_unique(
                &mut blind_dir,
                PathBuf::from(take_value(&mut iter, "--blind")?),
                "--blind",
            )?,
            other => {
                return Err(EvalError::Usage(format!(
                    "unknown `verify-checkpoints` flag '{other}'"
                )));
            }
        }
    }
    let _ = error_format;

    let opts = VerifyCheckpointsOptions {
        checkpoints_dir: checkpoints_dir.ok_or_else(|| {
            EvalError::Usage("`verify-checkpoints` requires `--checkpoints <dir>`".to_owned())
        })?,
        out_path: out_path.ok_or_else(|| {
            EvalError::Usage("`verify-checkpoints` requires `--out <file>`".to_owned())
        })?,
        blind_dir,
    };
    let report = run_verify_checkpoints(&opts, git_sha)?;
    writeln!(
        stdout,
        "verified_count={} verified_checkpoints_sha256={} engine_build_id={}",
        report.verified_count, report.verified_checkpoints_sha256, report.engine_build_id
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_freeze(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut blind_dir: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut control_wording_arm: Option<String> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut verified_checkpoints_path: Option<PathBuf> = None;
    let mut scorer_crate_dir: Option<PathBuf> = None;
    let mut communication: Option<CommunicationMode> = None;
    let mut arm_map_dir: Option<PathBuf> = None;
    let mut run_dirs: Vec<PathBuf> = Vec::new();

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--blind" => set_unique(
                &mut blind_dir,
                PathBuf::from(take_value(&mut iter, "--blind")?),
                "--blind",
            )?,
            "--config" => set_unique(
                &mut config_path,
                PathBuf::from(take_value(&mut iter, "--config")?),
                "--config",
            )?,
            "--control-wording-arm" => set_unique(
                &mut control_wording_arm,
                take_value(&mut iter, "--control-wording-arm")?,
                "--control-wording-arm",
            )?,
            "--out" => set_unique(
                &mut out_path,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--verified-checkpoints" => set_unique(
                &mut verified_checkpoints_path,
                PathBuf::from(take_value(&mut iter, "--verified-checkpoints")?),
                "--verified-checkpoints",
            )?,
            "--scorer-crate-dir" => set_unique(
                &mut scorer_crate_dir,
                PathBuf::from(take_value(&mut iter, "--scorer-crate-dir")?),
                "--scorer-crate-dir",
            )?,
            "--communication" => {
                let raw = take_value(&mut iter, "--communication")?;
                set_unique(
                    &mut communication,
                    CommunicationMode::parse(&raw).map_err(EvalError::Usage)?,
                    "--communication",
                )?;
            }
            "--arm-map" => set_unique(
                &mut arm_map_dir,
                PathBuf::from(take_value(&mut iter, "--arm-map")?),
                "--arm-map",
            )?,
            "--run" => run_dirs.push(PathBuf::from(take_value(&mut iter, "--run")?)),
            other => {
                return Err(EvalError::Usage(format!("unknown `freeze` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    let opts = FreezeOptions {
        blind_dir: blind_dir
            .ok_or_else(|| EvalError::Usage("`freeze` requires `--blind <dir>`".to_owned()))?,
        config_path: config_path
            .ok_or_else(|| EvalError::Usage("`freeze` requires `--config <file>`".to_owned()))?,
        control_wording_arm: control_wording_arm.ok_or_else(|| {
            EvalError::Usage("`freeze` requires `--control-wording-arm <label>`".to_owned())
        })?,
        out_path: out_path
            .ok_or_else(|| EvalError::Usage("`freeze` requires `--out <file>`".to_owned()))?,
        verified_checkpoints_path: verified_checkpoints_path.ok_or_else(|| {
            EvalError::MissingVerifiedCheckpoints(
                "`freeze` requires `--verified-checkpoints <file>`".to_owned(),
            )
        })?,
        scorer_crate_dir,
    };
    let freeze = run_freeze_with_communication_and_provenance(
        &opts,
        communication,
        arm_map_dir.as_deref(),
        &run_dirs,
        git_sha,
    )?;
    writeln!(
        stdout,
        "freeze_written={} config_sha256={} manifest_sha256={} verified_checkpoints_sha256={}",
        opts.out_path.display(),
        freeze.scorer_config_sha256,
        freeze.blind_inputs_manifest_sha256,
        freeze.verified_checkpoints_sha256
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_join(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut freeze_path: Option<PathBuf> = None;
    let mut arm_map_dir: Option<PathBuf> = None;
    let mut scores_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut verified_checkpoints_path: Option<PathBuf> = None;
    let mut blind_dir: Option<PathBuf> = None;
    let mut source_game_dirs: Vec<PathBuf> = Vec::new();

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--freeze" => set_unique(
                &mut freeze_path,
                PathBuf::from(take_value(&mut iter, "--freeze")?),
                "--freeze",
            )?,
            "--arm-map" => set_unique(
                &mut arm_map_dir,
                PathBuf::from(take_value(&mut iter, "--arm-map")?),
                "--arm-map",
            )?,
            "--scores" => set_unique(
                &mut scores_dir,
                PathBuf::from(take_value(&mut iter, "--scores")?),
                "--scores",
            )?,
            "--out" => set_unique(
                &mut out_dir,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--verified-checkpoints" => set_unique(
                &mut verified_checkpoints_path,
                PathBuf::from(take_value(&mut iter, "--verified-checkpoints")?),
                "--verified-checkpoints",
            )?,
            "--blind" => set_unique(
                &mut blind_dir,
                PathBuf::from(take_value(&mut iter, "--blind")?),
                "--blind",
            )?,
            "--source-game" => {
                source_game_dirs.push(PathBuf::from(take_value(&mut iter, "--source-game")?));
            }
            other => {
                return Err(EvalError::Usage(format!("unknown `join` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    let opts = JoinOptions {
        freeze_path: freeze_path
            .ok_or_else(|| EvalError::Usage("`join` requires `--freeze <file>`".to_owned()))?,
        arm_map_dir: arm_map_dir
            .ok_or_else(|| EvalError::Usage("`join` requires `--arm-map <dir>`".to_owned()))?,
        scores_dir: scores_dir
            .ok_or_else(|| EvalError::Usage("`join` requires `--scores <dir>`".to_owned()))?,
        out_dir: out_dir
            .ok_or_else(|| EvalError::Usage("`join` requires `--out <dir>`".to_owned()))?,
        verified_checkpoints_path,
        blind_dir,
        source_game_dirs,
    };
    let report = run_join(&opts)?;
    writeln!(
        stdout,
        "states_joined={} decisions_joined={}",
        report.states_joined, report.decisions_joined
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_report(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut branch_dirs: Vec<PathBuf> = Vec::new();
    let mut joined_path: Option<PathBuf> = None;
    let mut seed_block_path: Option<PathBuf> = None;
    let mut bootstrap_seed: Option<u64> = None;
    let mut bootstrap_samples: Option<usize> = None;
    let mut format: Option<ReportOutputFormat> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut out_json_path: Option<PathBuf> = None;
    let mut out_text_path: Option<PathBuf> = None;

    let mut iter = args.iter().cloned().peekable();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--branches" => {
                let first = take_value(&mut iter, "--branches")?;
                for part in first.split(',').filter(|p| !p.trim().is_empty()) {
                    branch_dirs.push(PathBuf::from(part.trim()));
                }
                while let Some(next_os) = iter.peek() {
                    let s = next_os.to_string_lossy();
                    if s.starts_with("--") {
                        break;
                    }
                    let val = take_value(&mut iter, "--branches")?;
                    for part in val.split(',').filter(|p| !p.trim().is_empty()) {
                        branch_dirs.push(PathBuf::from(part.trim()));
                    }
                }
            }
            "--joined" => set_unique(
                &mut joined_path,
                PathBuf::from(take_value(&mut iter, "--joined")?),
                "--joined",
            )?,
            "--seed-block" => set_unique(
                &mut seed_block_path,
                PathBuf::from(take_value(&mut iter, "--seed-block")?),
                "--seed-block",
            )?,
            "--bootstrap-seed" => {
                let raw = take_value(&mut iter, "--bootstrap-seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --bootstrap-seed '{raw}'")))?;
                set_unique(&mut bootstrap_seed, parsed, "--bootstrap-seed")?;
            }
            "--bootstrap-samples" => {
                let raw = take_value(&mut iter, "--bootstrap-samples")?;
                let parsed = raw.parse().map_err(|_| {
                    EvalError::Usage(format!("invalid --bootstrap-samples '{raw}'"))
                })?;
                set_unique(&mut bootstrap_samples, parsed, "--bootstrap-samples")?;
            }
            "--format" => {
                let raw = take_value(&mut iter, "--format")?;
                set_unique(
                    &mut format,
                    ReportOutputFormat::parse(&raw).map_err(EvalError::Usage)?,
                    "--format",
                )?;
            }
            "--out" => set_unique(
                &mut out_dir,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--out-json" => set_unique(
                &mut out_json_path,
                PathBuf::from(take_value(&mut iter, "--out-json")?),
                "--out-json",
            )?,
            "--out-text" => set_unique(
                &mut out_text_path,
                PathBuf::from(take_value(&mut iter, "--out-text")?),
                "--out-text",
            )?,
            other => {
                return Err(EvalError::Usage(format!("unknown `report` flag '{other}'")));
            }
        }
    }
    let _ = error_format;

    let opts = ReportOptions {
        branch_dirs,
        joined_path,
        seed_block_path,
        bootstrap_seed: bootstrap_seed.unwrap_or(DEFAULT_REPORT_BOOTSTRAP_SEED),
        bootstrap_samples: bootstrap_samples.unwrap_or(DEFAULT_REPORT_BOOTSTRAP_SAMPLES),
        out_dir,
        out_json_path,
        out_text_path,
    };
    let result = run_report(&opts)?;
    let rendered = match format.unwrap_or(ReportOutputFormat::Text) {
        ReportOutputFormat::Text => &result.text,
        ReportOutputFormat::Json => &result.json,
    };
    stdout
        .write_all(rendered.as_bytes())
        .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn cmd_seed_block(
    args: &[OsString],
    mut error_format: Option<ErrorFormat>,
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut seeds: Vec<u64> = Vec::new();
    let mut seats_path: Option<PathBuf> = None;
    let mut arm: Option<EvalArm> = None;
    let mut communication: Option<CommunicationMode> = None;
    let mut turns: Option<u8> = None;
    let mut table_id_base: Option<u64> = None;
    let mut block_seed: Option<u64> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();
    let mut init_turn0: Option<bool> = None;
    let mut bot_tie_seed: Option<u64> = None;

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        if parse_error_format_flag(&arg, &mut iter, &mut error_format)? {
            continue;
        }
        match arg.as_str() {
            "--seeds" => {
                let raw = take_value(&mut iter, "--seeds")?;
                for part in raw.split(',').filter(|p| !p.trim().is_empty()) {
                    let parsed = part.trim().parse::<u64>().map_err(|_| {
                        EvalError::Usage(format!("invalid `--seeds` integer '{part}'"))
                    })?;
                    seeds.push(parsed);
                }
            }
            "--seats" => set_unique(
                &mut seats_path,
                PathBuf::from(take_value(&mut iter, "--seats")?),
                "--seats",
            )?,
            "--arm" => {
                let raw = take_value(&mut iter, "--arm")?;
                set_unique(
                    &mut arm,
                    EvalArm::parse(&raw).map_err(EvalError::Usage)?,
                    "--arm",
                )?;
            }
            "--communication" => {
                let raw = take_value(&mut iter, "--communication")?;
                set_unique(
                    &mut communication,
                    CommunicationMode::parse(&raw).map_err(EvalError::Usage)?,
                    "--communication",
                )?;
            }
            "--turns" => {
                let raw = take_value(&mut iter, "--turns")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --turns '{raw}'")))?;
                set_unique(&mut turns, parsed, "--turns")?;
            }
            "--table-id-base" => {
                let raw = take_value(&mut iter, "--table-id-base")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --table-id-base '{raw}'")))?;
                set_unique(&mut table_id_base, parsed, "--table-id-base")?;
            }
            "--block-seed" => {
                let raw = take_value(&mut iter, "--block-seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --block-seed '{raw}'")))?;
                set_unique(&mut block_seed, parsed, "--block-seed")?;
            }
            "--out" => set_unique(
                &mut out_dir,
                PathBuf::from(take_value(&mut iter, "--out")?),
                "--out",
            )?,
            "--allow-vm-host" => allowed_vm_hosts.push(take_value(&mut iter, "--allow-vm-host")?),
            "--init-turn0" => set_unique(&mut init_turn0, true, "--init-turn0")?,
            "--bot-tie-seed" => {
                let raw = take_value(&mut iter, "--bot-tie-seed")?;
                let parsed = raw
                    .parse()
                    .map_err(|_| EvalError::Usage(format!("invalid --bot-tie-seed '{raw}'")))?;
                set_unique(&mut bot_tie_seed, parsed, "--bot-tie-seed")?;
            }
            other => {
                return Err(EvalError::Usage(format!(
                    "unknown `seed-block` flag '{other}'"
                )));
            }
        }
    }
    let _ = error_format;

    let env_key = ApiKey::from_env().ok();
    let redact_ref = env_key.as_ref().or_else(|| redaction_keys.first());
    for host in &allowed_vm_hosts {
        let _ = validate_vm_host_allowance(host)?;
    }

    let opts = SeedBlockOptions {
        seeds,
        seats_path: seats_path
            .ok_or_else(|| EvalError::Usage("`seed-block` requires `--seats <file>`".to_owned()))?,
        arm: arm.unwrap_or(EvalArm::Off),
        communication: communication.unwrap_or(CommunicationMode::Talk),
        turns: turns.unwrap_or(HARD_TURN_CAP),
        table_id_base: table_id_base.unwrap_or(1),
        block_seed: block_seed.unwrap_or(DEFAULT_SEED_BLOCK_RNG_SEED),
        out_dir: out_dir
            .ok_or_else(|| EvalError::Usage("`seed-block` requires `--out <dir>`".to_owned()))?,
        allowed_vm_hosts,
        init_turn0: init_turn0.unwrap_or(false),
        bot_tie_seed,
    };
    let manifest = run_seed_block_with_git_sha(&opts, redact_ref, git_sha)?;
    let total_games: usize = manifest.blocks.iter().map(|b| b.games.len()).sum();
    writeln!(
        stdout,
        "seed_blocks={} rotated_games={} out={}",
        manifest.blocks.len(),
        total_games,
        opts.out_dir.display()
    )
    .map_err(|e| EvalError::Io(format!("write stdout: {e}")))?;
    Ok(())
}

fn parse_memory_mode(raw: &str) -> Result<MemoryMode, EvalError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "snapshot" => Ok(MemoryMode::Snapshot),
        "emc" => Ok(MemoryMode::Emc),
        "full" => Ok(MemoryMode::Full),
        other => Err(EvalError::Usage(format!(
            "--memory-mode must be 'snapshot', 'emc', or 'full', got '{other}'"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_with_transport<F, T>(
    seats_path: &Path,
    communication: CommunicationMode,
    live: bool,
    cap_credits: Option<f64>,
    cap_gpu_secs: Option<f64>,
    mock_dir: Option<&Path>,
    allowed_vm_hosts: &[String],
    redaction_keys: &[ApiKey],
    action: F,
) -> Result<T, EvalError>
where
    F: FnOnce(
        &dyn league_relay::Transport,
        bool,
        Option<f64>,
        Option<f64>,
        Option<&ApiKey>,
    ) -> Result<T, EvalError>,
{
    let env_key = ApiKey::from_env().ok();
    let redact_ref = env_key.as_ref().or_else(|| redaction_keys.first());
    let any_forbidden_local_key = FORBIDDEN_LOCAL_KEY_ENVS
        .iter()
        .any(|var| std::env::var_os(var).is_some());
    for host in allowed_vm_hosts {
        let _ = validate_vm_host_allowance(host)?;
    }

    let seats = SeatFile::load_with_allowed_hosts(seats_path, redact_ref, allowed_vm_hosts)?;
    validate_eval_seats_for_communication(&seats, communication)?;

    if let Some(dir) = mock_dir {
        let mock = MockDirTransport::load_with_key(dir, redact_ref)?;
        action(&mock, false, cap_credits, cap_gpu_secs, redact_ref)
    } else if seats.has_local_seat() {
        let local_gate = LocalGate::acquire(
            live,
            cap_gpu_secs,
            any_forbidden_local_key,
            allowed_vm_hosts,
        )?;
        let gpu_cap = Some(local_gate.cap_gpu_secs());
        let local_transport = LocalOpenAiTransport::new(local_gate);
        action(&local_transport, live, cap_credits, gpu_cap, None)
    } else if seats.has_openrouter_seat() {
        let key_res = ApiKey::from_env_reader(|k| {
            if k == OPENROUTER_API_KEY_ENV {
                std::env::var(k).ok()
            } else {
                None
            }
        });
        let gate = LiveGate::acquire(live, cap_credits, key_res)?;
        let credits = Some(gate.cap_credits());
        let ureq = UreqTransport::new(gate);
        action(&ureq, true, credits, cap_gpu_secs, redact_ref)
    } else {
        action(&NoopTransport, false, None, None, redact_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommand_help_dispatches_per_command_usage_defaults_and_multivalue_syntax() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(execute_cli(["--help".into()], &mut out, &mut err), 0);
        let top_help = String::from_utf8_lossy(&out).into_owned();
        assert!(top_help.contains("league-eval <COMMAND> --help"));
        assert!(top_help.contains("EXIT CODES:"));
        assert!(top_help.contains("--error-format <text|json>"));
        assert!(top_help.contains("REFUSALS & NO_REPLY BREAKDOWN"));
        assert!(top_help.contains("schema_cmt"));
        assert!(top_help.contains("contrast metrics"));
        for line in top_help.lines() {
            assert!(
                line.chars().count() <= 100,
                "top-level --help line exceeds 100 cols ({}): {line}",
                line.chars().count()
            );
        }

        let cases: &[(&str, &[&str])] = &[
            (
                "play",
                &[
                    "--game-dir",
                    "--communication",
                    "default: `talk`",
                    "--table-id",
                    "default: `1`",
                    "--turns",
                    "default: `32`",
                    "--memory-mode",
                    "default: `snapshot`",
                    "repeatable",
                    "backend: \"local\"",
                    "UNSUPPORTED_EVAL_MODEL_BACKEND",
                    "EXIT CODES:",
                ],
            ),
            (
                "branch",
                &[
                    "--checkpoint",
                    "--list",
                    "--arm | --arms",
                    "default: `off,control,on`",
                    "comma-separated and/or repeatable",
                    "--memory-mode",
                    "backend: \"local\"",
                    "UNSUPPORTED_EVAL_MODEL_BACKEND",
                    "branch_summary.json",
                    "EXIT CODES:",
                ],
            ),
            (
                "select",
                &[
                    "--games",
                    "comma-separated and/or repeatable",
                    "--per-game",
                    "default: `6`",
                    "--strata",
                    "default: `2,2,2`",
                    "EXIT CODES:",
                ],
            ),
            (
                "seed-block",
                &[
                    "--seeds",
                    "comma-separated and/or repeatable",
                    "--block-seed",
                    "default: `20261127`",
                    "--table-id-base",
                    "default: `1`",
                    "--turns",
                    "default: `32`",
                    "--init-turn0",
                    "--bot-tie-seed",
                    "EXIT CODES:",
                ],
            ),
            (
                "build-blind-inputs",
                &[
                    "--run",
                    "multi-arg",
                    "comma-separated",
                    "--out-blind",
                    "--out-arm-map",
                    "--out-checkpoints",
                    "EXIT CODES:",
                ],
            ),
            (
                "verify-checkpoints",
                &[
                    "--checkpoints",
                    "--out",
                    "--blind",
                    "crate_git_sha",
                    "read-only",
                    "EXIT CODES:",
                ],
            ),
            (
                "freeze",
                &[
                    "--verified-checkpoints",
                    "--control-wording-arm",
                    "repeatable only",
                    "--communication",
                    "EXIT CODES:",
                ],
            ),
            (
                "join",
                &[
                    "--freeze",
                    "--arm-map",
                    "--scores",
                    "--verified-checkpoints",
                    "--source-game",
                    "repeatable only",
                    "joined_decisions.json",
                    "per_arm_summary.json",
                    "EXIT CODES:",
                ],
            ),
            (
                "report",
                &[
                    "--branches",
                    "multi-arg",
                    "comma-separated",
                    "--seed-block",
                    "--bootstrap-seed",
                    "default: `20261127`",
                    "--bootstrap-samples",
                    "default: `10000`",
                    "--format",
                    "default: `text`",
                    "REFUSALS & NO_REPLY BREAKDOWN",
                    "ma_inv",
                    "LATENCY & TOKEN DIAGNOSTICS",
                    "len_clip",
                    "schema_cmt",
                    "JOINED SCORING & MECHANISMS",
                    "sensitivity_indep_percentile",
                    "EXIT CODES:",
                ],
            ),
        ];

        for (subcmd, expected_tokens) in cases {
            for flag in ["--help", "-h"] {
                out.clear();
                err.clear();
                assert_eq!(
                    execute_cli([(*subcmd).into(), flag.into()], &mut out, &mut err),
                    0,
                    "`{subcmd} {flag}` failed: {}",
                    String::from_utf8_lossy(&err)
                );
                assert!(err.is_empty(), "`{subcmd} {flag}` wrote stderr");
                let text = String::from_utf8_lossy(&out).into_owned();
                for line in text.lines() {
                    assert!(
                        line.chars().count() <= 100,
                        "`{subcmd} {flag}` line exceeds 100 cols ({}): {line}",
                        line.chars().count()
                    );
                }
                assert!(
                    text.contains(&format!("league-eval {subcmd}")),
                    "`{subcmd} {flag}` missing command synopsis:\n{text}"
                );
                for &token in *expected_tokens {
                    assert!(
                        text.contains(token),
                        "`{subcmd} {flag}` help missing `{token}`:\n{text}"
                    );
                }
            }
        }

        out.clear();
        err.clear();
        assert_eq!(
            execute_cli(["unknowncmd".into(), "--help".into()], &mut out, &mut err),
            1
        );
        assert!(String::from_utf8_lossy(&err).contains("INVALID_USAGE"));
    }

    #[test]
    fn seed_block_and_report_new_flag_parse_rejections() {
        let cases: &[&[&str]] = &[
            &[
                "seed-block",
                "--seeds",
                "1",
                "--seats",
                "s.json",
                "--out",
                "o",
                "--bot-tie-seed",
                "abc",
            ],
            &[
                "seed-block",
                "--seeds",
                "1",
                "--seats",
                "s.json",
                "--out",
                "o",
                "--init-turn0",
                "--init-turn0",
            ],
            &[
                "seed-block",
                "--seeds",
                "1",
                "--seats",
                "s.json",
                "--out",
                "o",
                "--init-turn0",
                "--bot-tie-seed",
                "1",
                "--bot-tie-seed",
                "2",
            ],
            &[
                "report",
                "--branches",
                "b",
                "--seed-block",
                "a.json",
                "--seed-block",
                "b.json",
            ],
        ];
        for argv in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(
                execute_cli(argv.iter().copied().map(OsString::from), &mut out, &mut err),
                1,
                "expected failure for {argv:?}"
            );
            let err_s = String::from_utf8_lossy(&err);
            assert!(
                err_s.contains("INVALID_USAGE"),
                "expected INVALID_USAGE for {argv:?}, got: {err_s}"
            );
        }
    }

    #[test]
    fn silent_mode_tit_for_tat_baseline_fails_fast_before_transport_gates() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ml_eval_cli_silent_tft_{}_{stamp}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            panic!("mkdir: {e}");
        }
        let seats_path = dir.join("seats.json");
        let seats_json = r#"{
            "seats": [
                {
                    "guild": "Foundry",
                    "backend": "local",
                    "base_url": "http://127.0.0.1:18080/v1",
                    "model": "Qwen/Qwen3-32B",
                    "temperature": 0.0,
                    "max_output_tokens": 512,
                    "timeout_secs": 5.0,
                    "max_gpu_secs_per_call": 10.0,
                    "scratchpad": false
                },
                { "guild": "Quarry", "backend": "file", "model": "tit-for-tat" },
                { "guild": "Harbor", "backend": "file", "model": "ClubBot" },
                { "guild": "Mint", "backend": "file", "model": "ClubBot" }
            ]
        }"#;
        if let Err(e) = std::fs::write(&seats_path, seats_json) {
            panic!("write seats: {e}");
        }
        let wrapper_path = dir.join("wrapper.md");
        if let Err(e) = std::fs::write(&wrapper_path, "dummy") {
            panic!("write wrapper: {e}");
        }
        let seats_s = seats_path.to_string_lossy().into_owned();
        let wrapper_s = wrapper_path.to_string_lossy().into_owned();
        let game_s = dir.join("game").to_string_lossy().into_owned();
        let out_s = dir.join("branch_out").to_string_lossy().into_owned();
        let missing_mock_s = dir
            .join("does_not_exist_mock")
            .to_string_lossy()
            .into_owned();
        let missing_ckpt_s = dir
            .join("missing_ckpt_prefix")
            .to_string_lossy()
            .into_owned();

        let cases: &[Vec<&str>] = &[
            vec![
                "play",
                "--communication",
                "silent",
                "--game-dir",
                &game_s,
                "--seats",
                &seats_s,
                "--wrapper",
                &wrapper_s,
                "--arm",
                "off",
                "--seed",
                "7",
            ],
            vec![
                "play",
                "--communication",
                "silent",
                "--game-dir",
                &game_s,
                "--seats",
                &seats_s,
                "--wrapper",
                &wrapper_s,
                "--arm",
                "off",
                "--seed",
                "7",
                "--mock-dir",
                &missing_mock_s,
            ],
            vec![
                "branch",
                "--communication",
                "silent",
                "--checkpoint",
                &missing_ckpt_s,
                "--seat",
                "0",
                "--seats",
                &seats_s,
                "--wrapper",
                &wrapper_s,
                "--out",
                &out_s,
            ],
        ];
        for argv in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(argv.iter().copied().map(OsString::from), &mut out, &mut err);
            let err_str = String::from_utf8_lossy(&err).into_owned();
            assert_eq!(code, 1, "expected exit 1 for {argv:?}, stderr: {err_str}");
            assert!(
                err_str.contains("BASELINE_REQUIRES_TALK"),
                "expected BASELINE_REQUIRES_TALK before LocalGate/MockDir for {argv:?}, got: {err_str}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
