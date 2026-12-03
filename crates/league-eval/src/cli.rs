//! CLI argument parsing and dispatch for `league-eval` (`play`, `branch`, `select`).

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
    run_play_with_communication_and_git_sha, validate_eval_seats_file,
};
use crate::freeze_gate::{
    FreezeOptions, JoinOptions, run_freeze_with_communication_and_provenance, run_join,
};
use crate::records::{CommunicationMode, EvalArm, summarize_branch_outcomes};
use crate::report::{
    DEFAULT_REPORT_BOOTSTRAP_SAMPLES, DEFAULT_REPORT_BOOTSTRAP_SEED, ReportOptions,
    ReportOutputFormat, run_report,
};
use crate::seed_block::{DEFAULT_SEED_BLOCK_RNG_SEED, SeedBlockOptions, run_seed_block};
use crate::select::{SelectOptions, run_select};
use crate::serving::CrateGitShaSource;
use crate::verify_checkpoints::{VerifyCheckpointsOptions, run_verify_checkpoints};
use crate::{EXIT_OK, EvalError};

const HELP_TEXT: &str = "\
Merchant League Evaluation Mode harness

USAGE:
  league-eval [--error-format text|json] <COMMAND> [OPTIONS]
  league-eval --help | -h
  league-eval --version | -V

COMMANDS:
  play                Play up to `--turns` full turns from standard setup or turn-0 fork under `--arm <off|control|on>` and `--communication <talk|silent>`
  branch              Replay a frozen pre-act checkpoint across `--arms <off,control,on>` and `--communication <talk|silent>` holding peer actions fixed
  select              Deterministically select stratified early/mid/late pre-act checkpoints across games
  seed-block          Generate a deterministic 4-seat Latin-square rotational seed-block manifest
  build-blind-inputs  Build anonymized `blind_inputs/` and disjoint `arm_map/` from run directories
  verify-checkpoints  Verify pre-act checkpoints causally and atomically write read-only `verified_checkpoints.json`
  freeze              Write write-once `scorer_freeze.json` on a clean worktree before scoring or joining
  join                Enforce the freeze gate and join blind scores with `arm_map/` (descriptive only)
  report              Summarize branch runs with paired seed-level sign-flip p-values, studentized cluster CIs, and voided-game counts
";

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
            && val.to_string_lossy().eq_ignore_ascii_case("json")
        {
            return ErrorFormat::Json;
        }
        if let Some(val) = s.strip_prefix("--error-format=")
            && val.eq_ignore_ascii_case("json")
        {
            return ErrorFormat::Json;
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

fn run_cli_args(
    args: &[OsString],
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut iter = args.iter().cloned().peekable();
    let mut error_format: Option<ErrorFormat> = None;

    while let Some(arg) = iter.peek() {
        let s = arg.to_string_lossy();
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
        if s == "--error-format" {
            let _ = iter.next();
            let val = take_value(&mut iter, "--error-format")?;
            set_unique(
                &mut error_format,
                ErrorFormat::parse(&val)?,
                "--error-format",
            )?;
            continue;
        }
        if let Some(val) = s.strip_prefix("--error-format=") {
            set_unique(
                &mut error_format,
                ErrorFormat::parse(val)?,
                "--error-format",
            )?;
            let _ = iter.next();
            continue;
        }
        break;
    }
    let _ = error_format;

    let Some(subcmd_os) = iter.next() else {
        return Err(EvalError::Usage(
            "missing subcommand (`play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`); run with `--help`"
                .to_owned(),
        ));
    };
    let subcmd = subcmd_os.to_string_lossy();
    let rest: Vec<OsString> = iter.collect();
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        writeln!(stdout, "{HELP_TEXT}").map_err(|e| EvalError::Io(format!("write help: {e}")))?;
        return Ok(());
    }
    if rest.iter().any(|a| a == "--version" || a == "-V") {
        writeln!(stdout, "league-eval {}", env!("CARGO_PKG_VERSION"))
            .map_err(|e| EvalError::Io(format!("write version: {e}")))?;
        return Ok(());
    }

    match subcmd.as_ref() {
        "play" => cmd_play(&rest, redaction_keys, git_sha, stdout),
        "branch" => cmd_branch(&rest, redaction_keys, git_sha, stdout),
        "select" => cmd_select(&rest, stdout),
        "seed-block" => cmd_seed_block(&rest, redaction_keys, stdout),
        "build-blind-inputs" => cmd_build_blind_inputs(&rest, stdout),
        "verify-checkpoints" => cmd_verify_checkpoints(&rest, git_sha, stdout),
        "freeze" => cmd_freeze(&rest, git_sha, stdout),
        "join" => cmd_join(&rest, stdout),
        "report" => cmd_report(&rest, stdout),
        other => Err(EvalError::Usage(format!(
            "unknown subcommand '{other}'; expected `play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`"
        ))),
    }
}

fn cmd_play(
    args: &[OsString],
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
    redaction_keys: &[ApiKey],
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
                for part in raw.split(',').filter(|p| !p.trim().is_empty()) {
                    arms.push(EvalArm::parse(part).map_err(EvalError::Usage)?);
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

fn cmd_select(args: &[OsString], stdout: &mut dyn Write) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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

fn cmd_build_blind_inputs(args: &[OsString], stdout: &mut dyn Write) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
    let mut checkpoints_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut blind_dir: Option<PathBuf> = None;

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
    git_sha: &CrateGitShaSource<'_>,
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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

fn cmd_join(args: &[OsString], stdout: &mut dyn Write) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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

fn cmd_report(args: &[OsString], stdout: &mut dyn Write) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
    let mut branch_dirs: Vec<PathBuf> = Vec::new();
    let mut joined_path: Option<PathBuf> = None;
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
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
    redaction_keys: &[ApiKey],
    stdout: &mut dyn Write,
) -> Result<(), EvalError> {
    let mut error_format: Option<ErrorFormat> = None;
    let mut seeds: Vec<u64> = Vec::new();
    let mut seats_path: Option<PathBuf> = None;
    let mut arm: Option<EvalArm> = None;
    let mut communication: Option<CommunicationMode> = None;
    let mut turns: Option<u8> = None;
    let mut table_id_base: Option<u64> = None;
    let mut block_seed: Option<u64> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();

    let mut iter = args.iter().cloned();
    while let Some(arg_os) = iter.next() {
        let arg = arg_os
            .into_string()
            .map_err(|_| EvalError::Usage("argument contains non-UTF-8 characters".to_owned()))?;
        match arg.as_str() {
            "--error-format" => {
                let val = take_value(&mut iter, "--error-format")?;
                set_unique(
                    &mut error_format,
                    ErrorFormat::parse(&val)?,
                    "--error-format",
                )?;
            }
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
    };
    let manifest = run_seed_block(&opts, redact_ref)?;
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
    validate_eval_seats_file(&seats)?;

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
