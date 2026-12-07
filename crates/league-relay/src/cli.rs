//! Command-line parsing and execution for the `league-relay` binary.
//!
//! Kept in the library crate so every CLI validation, redaction, and exit-code
//! path is covered by both unit and integration tests.

use crate::error::{RelayError, ToStructuredError, scrub_structured_error_with_keys};
use crate::keystore::LocalKeyStore;
use crate::relay::{
    CallLogEntry, GameSetupRecord, MemoryMode, RelayDiagSink, ResponseFormatConfig, Round,
    SchemaProfile, SeatOutcome, TurnConfig, TurnSummary, run_turn_with_diag, validate_day,
    validate_scratchpad_setup,
};
use crate::remote_table::{
    GameTableLoopbackClient, RemoteTableInfo, build_scrubbed_transcript_bundle, write_atomic_bytes,
    write_scrubbed_transcript_file,
};
use crate::seats::{SeatBackend, SeatFile, validate_vm_host_allowance};
use crate::secret::{
    ApiKey, FORBIDDEN_LOCAL_KEY_ENVS, LEAGUE_LOG_LEVEL_ENV, LiveGate, LocalGate, LogLevel,
    MAX_REDACTION_SCAN_BYTES, MAX_UNRECORDED_CHARGE_SCAN_BYTES, OPENROUTER_API_KEY_ENV,
    collect_env_redaction_keys, panic_hook_log_level, redact_secrets,
    redact_secrets_multi_with_limit, set_panic_hook_log_level, truncate_after_redaction,
};
use crate::transport::{
    LocalOpenAiTransport, MockDirTransport, RawHttpResponse, Transport, TransportError,
    UreqTransport,
};
use crate::whisper_relay::{
    UnsignedWhisperEnvelope, WhisperRelayCoordinator, WhisperRelayStateSnapshot,
    WhisperTableConfig, batch_to_negotiation_inputs,
};
use crate::wording::{
    PreviewToolMode, build_control_turn_orders_tool_definition,
    build_discriminated_control_turn_orders_tool_definition,
    build_discriminated_preview_turn_orders_tool_definition,
    build_preview_turn_orders_tool_definition, canonical_tool_definition_sha256,
    control_wording_slot, preview_wording_slot, wording_slot,
};
use league_core::{AiPreviewRequest, preview_seat_bundle};
use league_seat_types::{
    AssetId, ConverterRunOrder, IntentHeader, OfferSide, ProjectDeliveryOrder, SealedOrderBundle,
    SeatIdentity, TurnPacePreset, TurnPhase,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Exit code `0`: clean completion (`SHIP_GATE.md` `:27`).
pub const EXIT_OK: i32 = 0;
/// Exit code `1`: user, CLI, or configuration error (`SHIP_GATE.md` `:27`).
pub const EXIT_USER_ERROR: i32 = 1;
/// Exit code `2`: runtime error (`UNRECORDED_CHARGE`, I/O, corrupt log, or zero-clean turn).
pub const EXIT_RUNTIME_ERROR: i32 = 2;
/// Exit code `3`: partial success (turn recorded cleanly with `>= 1` clean and `>= 1` failed seat).
pub const EXIT_PARTIAL_SUCCESS: i32 = 3;
/// Exit code `4`: `TURN_LOCKED` (`#21`) — a concurrent `league-relay turn` holds
/// `<game-dir>/relay/turn.lock`, or the lock was deleted/replaced mid-turn. Kept distinct from the
/// generic runtime error `2` so automation can single out and retry a lock refusal (`retryable`).
pub const EXIT_TURN_LOCKED: i32 = 4;

/// Output encoding selected by `--error-format` (`SHIP_GATE.md` `:26`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorFormat {
    /// Human-readable single-line redacted [`StructuredError`](crate::StructuredError) text (`default`).
    #[default]
    Text,
    /// Compact machine-readable [`StructuredError`](crate::StructuredError) JSON on `stderr`.
    Json,
}

impl ErrorFormat {
    /// Parse `"text"` or `"json"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, RelayError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(RelayError::Usage(
                "--error-format must be 'text' or 'json'".to_owned(),
            )),
        }
    }

    /// Lowercase CLI label (`"text"` or `"json"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

/// Usage text printed for `--help`.
pub const USAGE_TEXT: &str = concat!(
    "league-relay ",
    env!("CARGO_PKG_VERSION"),
    " - Merchant League seat relay & whisper-tick CLI\n\n\
Usage:
  league-relay turn --game-dir <dir> --day <DD> --round <talk|act>
      --seats <file> [options]
  league-relay prebook-check --seats <file> --wrapper <path>
      [--response-schema <path>] [options]
  league-relay whisper-tick --table-keys <file> --envelopes <file>
      --out-dir <dir> --table-id <id> --turn <N> --sub-round <K>
      [options]
  league-relay [join] --join <table-url> --seat <0..=5>
      --save-dir <dir> [--preset <season|live-club>]
      [--allow-loopback-http] [--export-replay[=<file>]]
      [--export-transcript[=<file>]] [options]

Options:
  --game-dir <dir>                 Game directory with to-seat/ and relay/ artifacts (`turn`;
                                   optional in `whisper-tick` with `--day` + `--batna-file`)
  --day <DD>                       Two-digit market day (`turn`, or paired with `--game-dir`
                                   + `--batna-file` in `whisper-tick`)
  --round <talk|act>               Round phase (`turn`)
  --seats <file>                   Path to seats.json config (`turn`, `prebook-check`)
  --wrapper <path>                 System wrapper markdown sent as role='system' (turn 1)
  --memory-mode <mode>             Prompt memory mode: snapshot (default), emc, or full
  --response-schema <path>         Optional JSON Schema sent in response_format (json_schema)
  --scratchpad                     Require persistent scratchpad notes (snapshot + schema)
  --no-scratchpad                  Disable persistent scratchpad notes for this run
  --mixed-scratchpad-arm           Permit mixing scratchpad and no-scratchpad seats
  --cap-gpu-secs <n>               Cumulative GPU-secs cap for local OpenAI-compat seats
  --allow-vm-host <host>           Extra VM-local server address allowed in local base_url
  --live                           Permit live OpenRouter calls (OPENROUTER_API_KEY + cap)
  --cap-credits <n>                Cumulative credit cap checked in relay/calls.jsonl
  --mock-dir <dir>                 Run against canned responses in <dir>/responses.json
  --preview-tool <off|control|on>  Act-round drafting or what-if preview tool (off default;
                                   prebook-check validates Act-round setup)
  --schema-profile <flat|discriminated>
                                   Act-round market_actions schema: flat (default, r2)
                                   or discriminated (oneOf per action_kind, r3)
  --communication <talk>           Play communication mode (only 'talk'; 'silent' is for
                                   league-eval)
  --table-keys <file>              Path to WhisperTableConfig JSON (`whisper-tick`)
  --envelopes <file>               Path to signed whisper envelopes JSON (`whisper-tick`)
  --out-dir <dir>                  Output directory for released batches (`whisper-tick`)
  --table-id <id>                  Non-negative table ID matching table-keys
  --turn <N>                       Turn number >= 1 (`whisper-tick`)
  --sub-round <K>                  Discrete sub-round number >= 1 (`whisper-tick`)
  --state-file <file>              Optional watermark state snapshot JSON (`whisper-tick`)
  --batna-file <file>              BATNA context JSON with `--game-dir` + `--day`
  --join <table-url>               Join Game Mode table (https:// or loopback http://) as
                                   a disclosed SEAT_AI_SYNDICATE seat
  --seat <0..=5>                   Seat index to claim when joining a Game Mode table
  --save-dir <dir>                 Local save/keystore dir for --join (.league/ inside).
                                   On Windows, place `--save-dir` inside a user-owned folder
                                   because `.league/` inherits its parent folder's permissions.
  --preset <season|live-club>      Expected turn-pace preset (Season 12h / Live Club 10m)
  --allow-loopback-http            Permit http://localhost alongside 127.0.0.1 / [::1]
  --export-replay[=<file>]         Opt-in replay JSON export at season close (default:
                                   `game-<table_id>.replay.json`)
  --export-transcript[=<file>]     Opt-in scrubbed transcript export at season close
                                   (off by default)
  --error-format <text|json>       Error encoding on stderr: text (default) or json
  --log-level <level>              Log verbosity: silent, normal (default), verbose, debug
                                   (or LEAGUE_LOG_LEVEL)
  -q, --silent                     Shorthand for --log-level silent
  -v, --verbose                    Shorthand for --log-level verbose (timings & caps)
  --debug                          Shorthand for --log-level debug (redacted transport,
                                   hash, lock metadata, backtrace)
  -h, --help                       Print this help message

Seats JSON (local overrides):
  tool_call_id_format                   Local seats only: auto|9char_alnum|verbatim
                                        (default: auto)
  reasoning.local_reasoning_budget_key  Optional [A-Za-z_][A-Za-z0-9_]* wire field
                                        override for budget_tokens
  tool_round_max_output_tokens          Optional positive max_tokens on tool rounds
  schema_commit_max_output_tokens       Optional positive max_tokens on SCHEMA_COMMIT

Exit codes:
  0  ok (EXIT_OK)
  1  user or configuration error (EXIT_USER_ERROR)
  2  runtime error (EXIT_RUNTIME_ERROR, incl. PREBOOK_CHECK_FAILED, UNRECORDED_CHARGE,
     zero-clean turn)
  3  partial success (EXIT_PARTIAL_SUCCESS: turn recorded with >= 1 clean & >= 1 failed)
  4  turn lock busy or invalid (EXIT_TURN_LOCKED: TURN_LOCKED)\n"
);

/// Parsed command-line request.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum CliCommand {
    /// Print help text and exit `0`.
    Help,
    /// Execute one `turn`.
    Turn(TurnArgs),
    /// Run a self-contained offline mock `turn` in a fresh temporary game directory (`P43-B3`).
    PrebookCheck(PrebookCheckArgs),
    /// Validate signed Game/Club whispers and release a discrete sub-round tick-barrier batch.
    WhisperTick(WhisperTickArgs),
    /// Join a loopback Game Mode table as a disclosed `SEAT_AI_SYNDICATE` automated seat.
    RemoteJoin(RemoteJoinArgs),
}

/// Parsed arguments for `league-relay --join <table-url>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteJoinArgs {
    /// `--join <table-url>` (`https://` remote or loopback `http://`).
    pub join_url: String,
    /// `--seat <0..=5>`
    pub seat: u8,
    /// `--save-dir <dir>`
    pub save_dir: PathBuf,
    /// Optional `--preset <season|live-club>` assertion against the remote table.
    pub preset: Option<TurnPacePreset>,
    /// Explicit opt-in permitting `http://localhost` for local testing.
    pub allow_loopback_http: bool,
    /// Opt-in season replay export (`false` by default).
    pub export_replay: bool,
    /// Optional explicit output file for `--export-replay=<FILE>`.
    pub export_replay_path: Option<PathBuf>,
    /// Opt-in transcript export (`false` by default).
    pub export_transcript: bool,
    /// Optional explicit output file for `--export-transcript=<FILE>`.
    pub export_transcript_path: Option<PathBuf>,
    /// `--error-format <text|json>`
    pub error_format: ErrorFormat,
    /// Explicit CLI `--log-level` override, if passed.
    pub log_level: Option<LogLevel>,
}

/// Parsed arguments for `league-relay whisper-tick`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperTickArgs {
    /// `--table-keys <file>`
    pub table_keys_path: PathBuf,
    /// `--envelopes <file>`
    pub envelopes_path: PathBuf,
    /// `--out-dir <dir>`
    pub out_dir: PathBuf,
    /// `--table-id <id>`
    pub table_id: u64,
    /// `--turn <N>`
    pub turn: u8,
    /// `--sub-round <K>`
    pub sub_round: u8,
    /// `--state-file <file>`
    pub state_file: Option<PathBuf>,
    /// Optional `--game-dir <dir>` for writing `to-seat/day-<DD>-act-<Guild>.negotiation.json`
    pub game_dir: Option<PathBuf>,
    /// Optional `--day <DD>` paired with `--game-dir` and `--batna-file`
    pub day: Option<String>,
    /// Optional `--batna-file <file>` paired with `--game-dir` and `--day`
    pub batna_file: Option<PathBuf>,
    /// `--error-format <text|json>`
    pub error_format: ErrorFormat,
    /// Explicit CLI `--log-level` / `-q` / `-v` / `--debug` override, if passed.
    pub log_level: Option<LogLevel>,
}

/// Parsed arguments for `league-relay prebook-check` (`P43-B3`).
#[derive(Debug, Clone, PartialEq)]
pub struct PrebookCheckArgs {
    /// `--seats <file>`
    pub seats_path: PathBuf,
    /// `--wrapper <path>`
    pub wrapper_path: PathBuf,
    /// `--response-schema <path>`
    pub response_schema_path: Option<PathBuf>,
    /// `--memory-mode <snapshot|emc|full>`
    pub memory_mode: MemoryMode,
    /// `--scratchpad` / `--no-scratchpad`
    pub scratchpad_requested: Option<bool>,
    /// `--mixed-scratchpad-arm`
    pub mixed_scratchpad_arm: bool,
    /// `--allow-vm-host <host>`
    pub allowed_vm_hosts: Vec<String>,
    /// `--preview-tool <off|control|on>`
    pub preview_tool: PreviewToolMode,
    /// `--schema-profile <flat|discriminated>`
    pub schema_profile: SchemaProfile,
    /// `--error-format <text|json>`
    pub error_format: ErrorFormat,
    /// Explicit CLI `--log-level` / `-q` / `-v` / `--debug` override, if passed.
    pub log_level: Option<LogLevel>,
}

/// Parsed arguments for `league-relay turn`.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnArgs {
    /// `--game-dir <dir>`
    pub game_dir: PathBuf,
    /// `--day <DD>`
    pub day: String,
    /// `--round <talk|act>`
    pub round: Round,
    /// `--seats <file>`
    pub seats_path: PathBuf,
    /// `--wrapper <path>`
    pub wrapper_path: Option<PathBuf>,
    /// `--memory-mode <snapshot|emc|full>`
    pub memory_mode: MemoryMode,
    /// `--response-schema <path>`
    pub response_schema_path: Option<PathBuf>,
    /// `--scratchpad` / `--no-scratchpad`
    pub scratchpad_requested: Option<bool>,
    /// `--mixed-scratchpad-arm`
    pub mixed_scratchpad_arm: bool,
    /// `--live`
    pub live: bool,
    /// `--cap-credits <n>`
    pub cap_credits: Option<f64>,
    /// `--cap-gpu-secs <n>`
    pub cap_gpu_secs: Option<f64>,
    /// `--allow-vm-host <host>`
    pub allowed_vm_hosts: Vec<String>,
    /// `--mock-dir <dir>`
    pub mock_dir: Option<PathBuf>,
    /// `--preview-tool <off|control|on>`
    pub preview_tool: PreviewToolMode,
    /// `--schema-profile <flat|discriminated>`
    pub schema_profile: SchemaProfile,
    /// `--error-format <text|json>`
    pub error_format: ErrorFormat,
    /// Explicit CLI `--log-level` / `-q` / `-v` / `--debug` override, if passed.
    pub log_level: Option<LogLevel>,
}

/// Parse CLI arguments (excluding `argv[0]`), never echoing flag values on unknown/key flags.
pub fn parse_args<I, S>(args: I) -> Result<CliCommand, RelayError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parse_args_with_key(args, None)
}

fn set_log_level_checked(slot: &mut Option<LogLevel>, next: LogLevel) -> Result<(), RelayError> {
    if let Some(prev) = *slot
        && prev != next
    {
        return Err(RelayError::Usage(format!(
            "conflicting log-level flags ('{}' and '{}')",
            prev.as_str(),
            next.as_str()
        )));
    }
    *slot = Some(next);
    Ok(())
}

fn try_consume_hygiene_flag(
    flag: &str,
    inline_val: Option<&str>,
    tokens: &[String],
    idx: usize,
    error_format: &mut ErrorFormat,
    seen_error_format: &mut Option<ErrorFormat>,
    log_level: &mut Option<LogLevel>,
) -> Result<Option<usize>, RelayError> {
    match flag {
        "--error-format" => {
            let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
            let parsed = ErrorFormat::parse(val)?;
            if let Some(prev) = *seen_error_format
                && prev != parsed
            {
                return Err(RelayError::Usage(format!(
                    "conflicting --error-format values ('{}' and '{}')",
                    prev.as_str(),
                    parsed.as_str()
                )));
            }
            *seen_error_format = Some(parsed);
            *error_format = parsed;
            Ok(Some(step))
        }
        "--log-level" => {
            let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
            let parsed = LogLevel::parse(val)?;
            set_log_level_checked(log_level, parsed)?;
            Ok(Some(step))
        }
        "-q" | "--silent" => {
            if inline_val.is_some() {
                return Err(RelayError::Usage(format!("{flag} takes no value")));
            }
            set_log_level_checked(log_level, LogLevel::Silent)?;
            Ok(Some(1))
        }
        "-v" | "--verbose" => {
            if inline_val.is_some() {
                return Err(RelayError::Usage(format!("{flag} takes no value")));
            }
            set_log_level_checked(log_level, LogLevel::Verbose)?;
            Ok(Some(1))
        }
        "--debug" => {
            if inline_val.is_some() {
                return Err(RelayError::Usage("--debug takes no value".to_owned()));
            }
            set_log_level_checked(log_level, LogLevel::Debug)?;
            Ok(Some(1))
        }
        _ => Ok(None),
    }
}

/// Best-effort scan of raw CLI arguments for `--error-format`, used when full parsing fails.
#[must_use]
pub fn infer_error_format_best_effort<I, S>(args: I) -> ErrorFormat
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut format = ErrorFormat::default();
    let mut idx = 0;
    while idx < tokens.len() {
        let arg = &tokens[idx];
        if let Some(val) = arg.strip_prefix("--error-format=") {
            if let Ok(parsed) = ErrorFormat::parse(val) {
                format = parsed;
            }
            idx += 1;
        } else if arg == "--error-format" {
            if let Some(next) = tokens.get(idx + 1)
                && let Ok(parsed) = ErrorFormat::parse(next)
            {
                format = parsed;
            }
            idx += 2;
        } else {
            idx += 1;
        }
    }
    format
}

/// Best-effort scan of raw CLI arguments and `LEAGUE_LOG_LEVEL` for early panic-hook setup.
pub fn infer_log_level_best_effort<I, S, E>(args: I, mut env_reader: E) -> LogLevel
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    E: FnMut(&str) -> Option<String>,
{
    let tokens: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut cli_level: Option<LogLevel> = None;
    let mut idx = 0;
    while idx < tokens.len() {
        let arg = &tokens[idx];
        if let Some(val) = arg.strip_prefix("--log-level=") {
            if let Ok(parsed) = LogLevel::parse(val) {
                cli_level = Some(parsed);
            }
            idx += 1;
        } else if arg == "--log-level" {
            if let Some(next) = tokens.get(idx + 1)
                && let Ok(parsed) = LogLevel::parse(next)
            {
                cli_level = Some(parsed);
            }
            idx += 2;
        } else if matches!(arg.as_str(), "-q" | "--silent") {
            cli_level = Some(LogLevel::Silent);
            idx += 1;
        } else if matches!(arg.as_str(), "-v" | "--verbose") {
            cli_level = Some(LogLevel::Verbose);
            idx += 1;
        } else if arg == "--debug" {
            cli_level = Some(LogLevel::Debug);
            idx += 1;
        } else {
            idx += 1;
        }
    }
    if let Some(lvl) = cli_level {
        return lvl;
    }
    if let Some(raw_env) = read_named_env(&mut env_reader, LEAGUE_LOG_LEVEL_ENV)
        && !raw_env.trim().is_empty()
        && let Ok(parsed) = LogLevel::parse(&raw_env)
    {
        return parsed;
    }
    LogLevel::Normal
}

/// Parse CLI arguments with an optional [`ApiKey`] so any shortened flag name is redacted before truncation.
pub fn parse_args_with_key<I, S>(
    args: I,
    redaction_key: Option<&ApiKey>,
) -> Result<CliCommand, RelayError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    if tokens.is_empty() {
        return Err(RelayError::Usage(
            "missing subcommand (expected 'turn', 'prebook-check', 'whisper-tick', 'join'/'--join', or '--help')".to_owned(),
        ));
    }

    let mut error_format = ErrorFormat::default();
    let mut seen_error_format: Option<ErrorFormat> = None;
    let mut log_level: Option<LogLevel> = None;

    let mut pos = 0;
    while pos < tokens.len() {
        let raw_arg = &tokens[pos];
        if matches!(raw_arg.as_str(), "-h" | "--help") {
            return Ok(CliCommand::Help);
        }
        if !raw_arg.starts_with('-') {
            break;
        }
        let (flag, inline_val) = match raw_arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw_arg.as_str(), None),
        };
        if is_forbidden_key_flag(flag) || looks_like_cli_secret(raw_arg) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }
        if matches!(
            flag,
            "--join"
                | "--seat"
                | "--save-dir"
                | "--preset"
                | "--allow-loopback-http"
                | "--export-replay"
                | "--export-transcript"
        ) {
            return parse_remote_join_args(
                &tokens[pos..],
                false,
                redaction_key,
                error_format,
                seen_error_format,
                log_level,
            );
        }
        if let Some(step) = try_consume_hygiene_flag(
            flag,
            inline_val,
            &tokens,
            pos,
            &mut error_format,
            &mut seen_error_format,
            &mut log_level,
        )? {
            pos += step;
            continue;
        }
        return Err(RelayError::Usage(format!(
            "unknown option '{}' before subcommand (expected 'turn', 'prebook-check', 'whisper-tick', 'join'/'--join', or '--help')",
            sanitize_flag_name(flag, redaction_key)
        )));
    }

    if pos >= tokens.len() {
        return Err(RelayError::Usage(
            "missing subcommand (expected 'turn', 'prebook-check', 'whisper-tick', 'join'/'--join', or '--help')".to_owned(),
        ));
    }
    if pos + 1 == tokens.len() && matches!(tokens[pos].as_str(), "-h" | "--help" | "help") {
        return Ok(CliCommand::Help);
    }
    if tokens[pos] == "prebook-check" {
        return parse_prebook_check_args(
            &tokens[pos..],
            redaction_key,
            error_format,
            seen_error_format,
            log_level,
        );
    }
    if tokens[pos] == "whisper-tick" {
        return parse_whisper_tick_args(
            &tokens[pos..],
            redaction_key,
            error_format,
            seen_error_format,
            log_level,
        );
    }
    if tokens[pos] == "join" {
        return parse_remote_join_args(
            &tokens[pos..],
            true,
            redaction_key,
            error_format,
            seen_error_format,
            log_level,
        );
    }
    if tokens[pos] != "turn" {
        let first_flag = tokens[pos].split('=').next().unwrap_or(&tokens[pos]);
        if is_forbidden_key_flag(first_flag) || looks_like_cli_secret(&tokens[pos]) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }
        return Err(RelayError::Usage(
            "unknown subcommand (expected 'turn', 'prebook-check', 'whisper-tick', 'join'/'--join', or '--help')"
                .to_owned(),
        ));
    }

    let sub_tokens = &tokens[pos..];
    let mut game_dir: Option<PathBuf> = None;
    let mut day: Option<String> = None;
    let mut round: Option<Round> = None;
    let mut seats_path: Option<PathBuf> = None;
    let mut wrapper_path: Option<PathBuf> = None;
    let mut memory_mode = MemoryMode::default();
    let mut response_schema_path: Option<PathBuf> = None;
    let mut scratchpad_requested: Option<bool> = None;
    let mut mixed_scratchpad_arm = false;
    let mut live = false;
    let mut cap_credits: Option<f64> = None;
    let mut cap_gpu_secs: Option<f64> = None;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();
    let mut mock_dir: Option<PathBuf> = None;
    let mut preview_tool = PreviewToolMode::default();
    let mut schema_profile = SchemaProfile::default();

    let mut idx = 1;
    while idx < sub_tokens.len() {
        let raw_arg = &sub_tokens[idx];
        if matches!(raw_arg.as_str(), "-h" | "--help") {
            return Ok(CliCommand::Help);
        }

        let (flag, inline_val) = match raw_arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw_arg.as_str(), None),
        };

        if is_forbidden_key_flag(flag) || looks_like_cli_secret(raw_arg) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }

        if let Some(step) = try_consume_hygiene_flag(
            flag,
            inline_val,
            sub_tokens,
            idx,
            &mut error_format,
            &mut seen_error_format,
            &mut log_level,
        )? {
            idx += step;
            continue;
        }

        match flag {
            "--live" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage("--live takes no value".to_owned()));
                }
                live = true;
                idx += 1;
            }
            "--game-dir" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                game_dir = Some(PathBuf::from(val));
                idx += step;
            }
            "--day" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                validate_day(val)?;
                day = Some(val.to_owned());
                idx += step;
            }
            "--round" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                round = Some(Round::parse(val)?);
                idx += step;
            }
            "--seats" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                seats_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--wrapper" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                wrapper_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--memory-mode" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                memory_mode = MemoryMode::parse(val)?;
                idx += step;
            }
            "--response-schema" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                response_schema_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--scratchpad" => {
                let req = match inline_val {
                    None => true,
                    Some("true") => true,
                    Some("false") => false,
                    Some(_) => {
                        return Err(RelayError::Usage(
                            "--scratchpad takes no value (or '=true' / '=false')".to_owned(),
                        ));
                    }
                };
                if scratchpad_requested.is_some_and(|prev| prev != req) {
                    return Err(RelayError::Usage(
                        "--scratchpad and --no-scratchpad cannot be used together".to_owned(),
                    ));
                }
                scratchpad_requested = Some(req);
                idx += 1;
            }
            "--no-scratchpad" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage(
                        "--no-scratchpad takes no value".to_owned(),
                    ));
                }
                if scratchpad_requested == Some(true) {
                    return Err(RelayError::Usage(
                        "--scratchpad and --no-scratchpad cannot be used together".to_owned(),
                    ));
                }
                scratchpad_requested = Some(false);
                idx += 1;
            }
            "--mixed-scratchpad-arm" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage(
                        "--mixed-scratchpad-arm takes no value".to_owned(),
                    ));
                }
                mixed_scratchpad_arm = true;
                idx += 1;
            }
            "--cap-credits" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                let parsed: f64 = val
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| {
                        RelayError::InvalidCap(
                            "--cap-credits must be a finite non-negative number".to_owned(),
                        )
                    })?;
                cap_credits = Some(parsed);
                idx += step;
            }
            "--cap-gpu-secs" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                let parsed: f64 = val
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| {
                        RelayError::InvalidCap(
                            "--cap-gpu-secs must be a finite non-negative number".to_owned(),
                        )
                    })?;
                cap_gpu_secs = Some(parsed);
                idx += step;
            }
            "--allow-vm-host" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                let normalized = validate_vm_host_allowance(val)?;
                if !allowed_vm_hosts.contains(&normalized) {
                    allowed_vm_hosts.push(normalized);
                }
                idx += step;
            }
            "--mock-dir" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                mock_dir = Some(PathBuf::from(val));
                idx += step;
            }
            "--preview-tool" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                preview_tool = PreviewToolMode::parse(val)?;
                idx += step;
            }
            "--schema-profile" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                schema_profile = SchemaProfile::parse(val)?;
                idx += step;
            }
            "--communication" => {
                let (val, step) = take_flag_value(flag, inline_val, sub_tokens, idx)?;
                parse_communication_cli_flag(val)?;
                idx += step;
            }
            other => {
                if !other.starts_with('-') {
                    return Err(RelayError::Usage(
                        "unexpected positional argument (all options require a '--flag')"
                            .to_owned(),
                    ));
                }
                return Err(RelayError::Usage(format!(
                    "unknown option '{}'",
                    sanitize_flag_name(other, redaction_key)
                )));
            }
        }
    }

    if live && mock_dir.is_some() {
        return Err(RelayError::Usage(
            "--live and --mock-dir cannot be used together".to_owned(),
        ));
    }
    if cap_credits.is_some() && cap_gpu_secs.is_some() {
        return Err(RelayError::Usage(
            "--cap-credits and --cap-gpu-secs cannot be used together".to_owned(),
        ));
    }

    Ok(CliCommand::Turn(TurnArgs {
        game_dir: game_dir
            .ok_or_else(|| RelayError::Usage("missing required --game-dir <dir>".to_owned()))?,
        day: day.ok_or_else(|| RelayError::Usage("missing required --day <DD>".to_owned()))?,
        round: round
            .ok_or_else(|| RelayError::Usage("missing required --round <talk|act>".to_owned()))?,
        seats_path: seats_path
            .ok_or_else(|| RelayError::Usage("missing required --seats <file>".to_owned()))?,
        wrapper_path,
        memory_mode,
        response_schema_path,
        scratchpad_requested,
        mixed_scratchpad_arm,
        live,
        cap_credits,
        cap_gpu_secs,
        allowed_vm_hosts,
        mock_dir,
        preview_tool,
        schema_profile,
        error_format,
        log_level,
    }))
}

fn parse_communication_cli_flag(raw: &str) -> Result<(), RelayError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "talk" => Ok(()),
        "silent" => Err(RelayError::SilentMarketEvalOnly(
            "`--communication silent` is refused in Play mode; use `league-eval`".to_owned(),
        )),
        _ => Err(RelayError::Usage(
            "--communication must be 'talk' or 'silent'".to_owned(),
        )),
    }
}

fn take_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    tokens: &'a [String],
    idx: usize,
) -> Result<(&'a str, usize), RelayError> {
    let (candidate, step) = match inline {
        Some(v) => (Some(v), 1),
        None => (tokens.get(idx + 1).map(String::as_str), 2),
    };
    match candidate {
        Some(v) if !v.is_empty() => Ok((v, step)),
        _ => Err(RelayError::Usage(format!(
            "option '{flag}' requires a non-empty value"
        ))),
    }
}

fn is_forbidden_key_flag(flag: &str) -> bool {
    let lower = flag.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "-k" | "--key"
            | "--api-key"
            | "--apikey"
            | "--openrouter-key"
            | "--openrouter-api-key"
            | "--openai-api-key"
            | "--vllm-api-key"
            | "--local-api-key"
            | "--token"
            | "--secret"
            | "--bearer"
    ) || lower.ends_with("-api-key")
}

fn looks_like_cli_secret(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("sk-")
        || lower.contains("sk-or-")
        || lower.contains("sk-proj-")
        || lower.starts_with("bearer ")
}

fn sanitize_flag_name(raw: &str, redaction_key: Option<&ApiKey>) -> String {
    let scrubbed_raw = redact_secrets(raw, redaction_key);
    let head = scrubbed_raw.split('=').next().unwrap_or(&scrubbed_raw);
    truncate_after_redaction(head, 48)
}

/// Transport used when every seat in the file uses the `file` backend.
pub struct NoopManualTransport;

impl Transport for NoopManualTransport {
    fn post_chat_completions(
        &self,
        _url: &str,
        _body: &str,
        _timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        Err(TransportError::Network(
            "manual-only transport cannot send network requests".to_owned(),
        ))
    }
}

struct PanicHookLevelGuard {
    previous: LogLevel,
}

impl Drop for PanicHookLevelGuard {
    fn drop(&mut self) {
        set_panic_hook_log_level(self.previous);
    }
}

fn read_named_env<E>(env_reader: &mut E, name: &str) -> Option<String>
where
    E: FnMut(&str) -> Option<String>,
{
    let probe = env_reader("__LEAGUE_RELAY_UNSET_PROBE__");
    let value = env_reader(name)?;
    if probe.as_deref() == Some(value.as_str()) {
        None
    } else {
        Some(value)
    }
}

fn resolve_log_level<E>(
    cli_override: Option<LogLevel>,
    env_reader: &mut E,
) -> Result<LogLevel, RelayError>
where
    E: FnMut(&str) -> Option<String>,
{
    if let Some(level) = cli_override {
        return Ok(level);
    }
    if let Some(raw_env) = read_named_env(env_reader, LEAGUE_LOG_LEVEL_ENV)
        && !raw_env.trim().is_empty()
    {
        return LogLevel::parse(&raw_env);
    }
    Ok(LogLevel::Normal)
}

/// Run CLI command with an injected environment lookup and output streams.
///
/// Exit codes (`SHIP_GATE.md` `:27`):
/// - `0` ([`EXIT_OK`]): clean completion, `--help`, or passing `prebook-check`.
/// - `1` ([`EXIT_USER_ERROR`]): invalid CLI arguments, forbidden secret placement, config/setup, or live-gate refusal.
/// - `2` ([`EXIT_RUNTIME_ERROR`]): runtime failure (`UNRECORDED_CHARGE`, I/O, corrupt log, failed `prebook-check`, or zero-clean `turn`).
/// - `3` ([`EXIT_PARTIAL_SUCCESS`]): `turn` recorded cleanly with `>= 1` clean seat and `>= 1` failed seat.
/// - `4` ([`EXIT_TURN_LOCKED`]): `TURN_LOCKED` (`#21`) — concurrent-turn or mid-turn lock-identity refusal (`retryable`).
pub fn execute_cli<I, S, E>(
    args: I,
    mut env_reader: E,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    E: FnMut(&str) -> Option<String>,
{
    let tokens: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut error_format = infer_error_format_best_effort(&tokens);
    let mut resolved_log_level = infer_log_level_best_effort(&tokens, |k| env_reader(k));

    let env_key = ApiKey::from_env_reader(|k| env_reader(k));
    let mut redaction_keys: Vec<ApiKey> = Vec::new();
    if let Ok(ref primary) = env_key {
        redaction_keys.push(primary.clone());
    }
    for extra in collect_env_redaction_keys(|k| env_reader(k)) {
        if !redaction_keys
            .iter()
            .any(|existing| existing.secret_str() == extra.secret_str())
        {
            redaction_keys.push(extra);
        }
    }
    let any_forbidden_local_key = env_key.is_ok()
        || FORBIDDEN_LOCAL_KEY_ENVS.iter().any(|env_name| {
            *env_name != OPENROUTER_API_KEY_ENV
                && env_reader(env_name).is_some_and(|val| !val.trim().is_empty())
        });

    let _panic_level_guard = PanicHookLevelGuard {
        previous: panic_hook_log_level(),
    };
    set_panic_hook_log_level(resolved_log_level);

    let mut diag_lines: Vec<String> = Vec::new();
    let outcome = run_cli_inner(
        &tokens,
        &env_key,
        any_forbidden_local_key,
        &redaction_keys,
        &mut env_reader,
        &mut error_format,
        &mut resolved_log_level,
        &mut diag_lines,
        stdout,
    );

    for line in &diag_lines {
        let _ = writeln!(stderr, "{line}");
    }

    match outcome {
        Ok(CliRunOutcome::Turn(summary)) => {
            if resolved_log_level != LogLevel::Silent {
                let rendered = redact_secrets_multi_with_limit(
                    &summary.format_paths_and_hashes(),
                    &redaction_keys,
                    MAX_UNRECORDED_CHARGE_SCAN_BYTES,
                );
                let _ = write!(stdout, "{rendered}");
            }
            summary.exit_code()
        }
        Ok(
            CliRunOutcome::PrebookOk
            | CliRunOutcome::Help
            | CliRunOutcome::WhisperTickOk
            | CliRunOutcome::RemoteJoinOk,
        ) => EXIT_OK,
        Err(e) => {
            let exit_code = e.exit_code();
            let scan_limit = e.redaction_scan_limit();
            let structured = scrub_structured_error_with_keys(
                &e.to_structured_error(),
                &redaction_keys,
                scan_limit,
            );
            match error_format {
                ErrorFormat::Text => {
                    let formatted = redact_secrets_multi_with_limit(
                        &structured.format_text(),
                        &redaction_keys,
                        MAX_UNRECORDED_CHARGE_SCAN_BYTES,
                    );
                    let _ = writeln!(stderr, "error: {formatted}");
                }
                ErrorFormat::Json => match structured.to_json_string() {
                    Ok(json) => {
                        let redacted = redact_secrets_multi_with_limit(
                            &json,
                            &redaction_keys,
                            MAX_UNRECORDED_CHARGE_SCAN_BYTES,
                        );
                        let _ = writeln!(stderr, "{redacted}");
                    }
                    Err(_) => {
                        let _ = writeln!(
                            stderr,
                            "{{\"code\":{},\"message\":\"internal error serialization failure\",\"hint\":\"report this bug\",\"retryable\":false}}",
                            serde_json::Value::String(structured.code.to_owned())
                        );
                    }
                },
            }
            exit_code
        }
    }
}

enum CliRunOutcome {
    Help,
    Turn(TurnSummary),
    PrebookOk,
    WhisperTickOk,
    RemoteJoinOk,
}

fn parse_prebook_check_args(
    tokens: &[String],
    redaction_key: Option<&ApiKey>,
    mut error_format: ErrorFormat,
    mut seen_error_format: Option<ErrorFormat>,
    mut log_level: Option<LogLevel>,
) -> Result<CliCommand, RelayError> {
    let mut seats_path: Option<PathBuf> = None;
    let mut wrapper_path: Option<PathBuf> = None;
    let mut response_schema_path: Option<PathBuf> = None;
    let mut memory_mode = MemoryMode::default();
    let mut scratchpad_requested: Option<bool> = None;
    let mut mixed_scratchpad_arm = false;
    let mut allowed_vm_hosts: Vec<String> = Vec::new();
    let mut preview_tool = PreviewToolMode::default();
    let mut schema_profile = SchemaProfile::default();

    let mut idx = 1;
    while idx < tokens.len() {
        let raw_arg = &tokens[idx];
        if matches!(raw_arg.as_str(), "-h" | "--help") {
            return Ok(CliCommand::Help);
        }
        let (flag, inline_val) = match raw_arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw_arg.as_str(), None),
        };
        if is_forbidden_key_flag(flag) || looks_like_cli_secret(raw_arg) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }
        if let Some(step) = try_consume_hygiene_flag(
            flag,
            inline_val,
            tokens,
            idx,
            &mut error_format,
            &mut seen_error_format,
            &mut log_level,
        )? {
            idx += step;
            continue;
        }
        match flag {
            "--seats" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                seats_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--wrapper" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                wrapper_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--response-schema" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                response_schema_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--memory-mode" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                memory_mode = MemoryMode::parse(val)?;
                idx += step;
            }
            "--scratchpad" => {
                let req = match inline_val {
                    None | Some("true") => true,
                    Some("false") => false,
                    Some(_) => {
                        return Err(RelayError::Usage(
                            "--scratchpad takes no value (or '=true' / '=false')".to_owned(),
                        ));
                    }
                };
                if scratchpad_requested.is_some_and(|prev| prev != req) {
                    return Err(RelayError::Usage(
                        "--scratchpad and --no-scratchpad cannot be used together".to_owned(),
                    ));
                }
                scratchpad_requested = Some(req);
                idx += 1;
            }
            "--no-scratchpad" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage(
                        "--no-scratchpad takes no value".to_owned(),
                    ));
                }
                if scratchpad_requested == Some(true) {
                    return Err(RelayError::Usage(
                        "--scratchpad and --no-scratchpad cannot be used together".to_owned(),
                    ));
                }
                scratchpad_requested = Some(false);
                idx += 1;
            }
            "--mixed-scratchpad-arm" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage(
                        "--mixed-scratchpad-arm takes no value".to_owned(),
                    ));
                }
                mixed_scratchpad_arm = true;
                idx += 1;
            }
            "--allow-vm-host" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                let normalized = validate_vm_host_allowance(val)?;
                if !allowed_vm_hosts.contains(&normalized) {
                    allowed_vm_hosts.push(normalized);
                }
                idx += step;
            }
            "--preview-tool" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                preview_tool = PreviewToolMode::parse(val)?;
                idx += step;
            }
            "--schema-profile" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                schema_profile = SchemaProfile::parse(val)?;
                idx += step;
            }
            "--communication" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                parse_communication_cli_flag(val)?;
                idx += step;
            }
            "--live" => {
                return Err(RelayError::Usage(
                    "prebook-check runs offline against mock transport only; omit --live"
                        .to_owned(),
                ));
            }
            other => {
                if !other.starts_with('-') {
                    return Err(RelayError::Usage(
                        "unexpected positional argument (all options require a '--flag')"
                            .to_owned(),
                    ));
                }
                return Err(RelayError::Usage(format!(
                    "unknown option '{}'",
                    sanitize_flag_name(other, redaction_key)
                )));
            }
        }
    }

    Ok(CliCommand::PrebookCheck(PrebookCheckArgs {
        seats_path: seats_path
            .ok_or_else(|| RelayError::Usage("missing required --seats <file>".to_owned()))?,
        wrapper_path: wrapper_path
            .ok_or_else(|| RelayError::Usage("missing required --wrapper <path>".to_owned()))?,
        response_schema_path,
        memory_mode,
        scratchpad_requested,
        mixed_scratchpad_arm,
        allowed_vm_hosts,
        preview_tool,
        schema_profile,
        error_format,
        log_level,
    }))
}

fn parse_whisper_tick_args(
    tokens: &[String],
    redaction_key: Option<&ApiKey>,
    mut error_format: ErrorFormat,
    mut seen_error_format: Option<ErrorFormat>,
    mut log_level: Option<LogLevel>,
) -> Result<CliCommand, RelayError> {
    let mut table_keys_path: Option<PathBuf> = None;
    let mut envelopes_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut table_id: Option<u64> = None;
    let mut turn: Option<u8> = None;
    let mut sub_round: Option<u8> = None;
    let mut state_file: Option<PathBuf> = None;
    let mut game_dir: Option<PathBuf> = None;
    let mut day: Option<String> = None;
    let mut batna_file: Option<PathBuf> = None;

    let mut idx = 1;
    while idx < tokens.len() {
        let raw_arg = &tokens[idx];
        if matches!(raw_arg.as_str(), "-h" | "--help") {
            return Ok(CliCommand::Help);
        }
        let (flag, inline_val) = match raw_arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw_arg.as_str(), None),
        };
        if is_forbidden_key_flag(flag) || looks_like_cli_secret(raw_arg) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }
        if let Some(step) = try_consume_hygiene_flag(
            flag,
            inline_val,
            tokens,
            idx,
            &mut error_format,
            &mut seen_error_format,
            &mut log_level,
        )? {
            idx += step;
            continue;
        }
        match flag {
            "--table-keys" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                table_keys_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--envelopes" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                envelopes_path = Some(PathBuf::from(val));
                idx += step;
            }
            "--out-dir" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                out_dir = Some(PathBuf::from(val));
                idx += step;
            }
            "--table-id" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                let parsed = val.parse::<u64>().map_err(|_| {
                    RelayError::Usage("--table-id must be a non-negative integer".to_owned())
                })?;
                table_id = Some(parsed);
                idx += step;
            }
            "--turn" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                let parsed = val.parse::<u8>().ok().filter(|n| *n >= 1).ok_or_else(|| {
                    RelayError::Usage("--turn must be an integer >= 1".to_owned())
                })?;
                turn = Some(parsed);
                idx += step;
            }
            "--sub-round" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                let parsed = val.parse::<u8>().ok().filter(|n| *n >= 1).ok_or_else(|| {
                    RelayError::Usage("--sub-round must be an integer >= 1".to_owned())
                })?;
                sub_round = Some(parsed);
                idx += step;
            }
            "--state-file" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                state_file = Some(PathBuf::from(val));
                idx += step;
            }
            "--game-dir" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                game_dir = Some(PathBuf::from(val));
                idx += step;
            }
            "--day" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                validate_day(val)?;
                day = Some(val.to_owned());
                idx += step;
            }
            "--batna-file" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                batna_file = Some(PathBuf::from(val));
                idx += step;
            }
            other => {
                if !other.starts_with('-') {
                    return Err(RelayError::Usage(
                        "unexpected positional argument (all options require a '--flag')"
                            .to_owned(),
                    ));
                }
                return Err(RelayError::Usage(format!(
                    "unknown option '{}'",
                    sanitize_flag_name(other, redaction_key)
                )));
            }
        }
    }

    let neg_flags_present = [game_dir.is_some(), day.is_some(), batna_file.is_some()]
        .into_iter()
        .filter(|b| *b)
        .count();
    if neg_flags_present != 0 && neg_flags_present != 3 {
        return Err(RelayError::Usage(
            "--game-dir, --day, and --batna-file must be supplied together".to_owned(),
        ));
    }

    Ok(CliCommand::WhisperTick(WhisperTickArgs {
        table_keys_path: table_keys_path
            .ok_or_else(|| RelayError::Usage("missing required --table-keys <file>".to_owned()))?,
        envelopes_path: envelopes_path
            .ok_or_else(|| RelayError::Usage("missing required --envelopes <file>".to_owned()))?,
        out_dir: out_dir
            .ok_or_else(|| RelayError::Usage("missing required --out-dir <dir>".to_owned()))?,
        table_id: table_id
            .ok_or_else(|| RelayError::Usage("missing required --table-id <id>".to_owned()))?,
        turn: turn.ok_or_else(|| RelayError::Usage("missing required --turn <N>".to_owned()))?,
        sub_round: sub_round
            .ok_or_else(|| RelayError::Usage("missing required --sub-round <K>".to_owned()))?,
        state_file,
        game_dir,
        day,
        batna_file,
        error_format,
        log_level,
    }))
}

fn run_whisper_tick(
    args: WhisperTickArgs,
    redaction_keys: &[ApiKey],
    stdout: &mut dyn Write,
    log_level: LogLevel,
) -> Result<CliRunOutcome, RelayError> {
    let redact_ref = redaction_keys.first();
    let keys_raw = fs::read_to_string(&args.table_keys_path).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not read {}: {e}", args.table_keys_path.display()),
            redact_ref,
        ))
    })?;
    let config: WhisperTableConfig = serde_json::from_str(&keys_raw).map_err(|e| {
        RelayError::SeatConfig(redact_secrets(
            &format!("invalid whisper table keys JSON: {e}"),
            redact_ref,
        ))
    })?;
    config.validate()?;
    if config.table_id.0 != args.table_id {
        return Err(RelayError::IncompatibleSetup(format!(
            "whisper table keys table_id {} != --table-id {}",
            config.table_id.0, args.table_id
        )));
    }

    let env_raw = fs::read_to_string(&args.envelopes_path).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not read {}: {e}", args.envelopes_path.display()),
            redact_ref,
        ))
    })?;
    let env_val: serde_json::Value = serde_json::from_str(&env_raw).map_err(|e| {
        RelayError::Usage(redact_secrets(
            &format!("invalid --envelopes JSON: {e}"),
            redact_ref,
        ))
    })?;
    let env_items: &[serde_json::Value] = if let Some(arr) = env_val.as_array() {
        arr.as_slice()
    } else if let Some(arr) = env_val.get("envelopes").and_then(|v| v.as_array()) {
        arr.as_slice()
    } else {
        return Err(RelayError::Usage(
            "--envelopes JSON must be an array or an object with an 'envelopes' array".to_owned(),
        ));
    };

    let mut coord = match &args.state_file {
        Some(path) if path.exists() => {
            let state_raw = fs::read_to_string(path).map_err(|e| {
                RelayError::Io(redact_secrets(
                    &format!("could not read {}: {e}", path.display()),
                    redact_ref,
                ))
            })?;
            let snap: WhisperRelayStateSnapshot =
                serde_json::from_str(&state_raw).map_err(|e| {
                    RelayError::CorruptLog(redact_secrets(
                        &format!("invalid whisper state JSON in {}: {e}", path.display()),
                        redact_ref,
                    ))
                })?;
            WhisperRelayCoordinator::from_snapshot(
                config.clone(),
                args.turn,
                args.sub_round,
                &snap,
            )?
        }
        _ => WhisperRelayCoordinator::new(config.clone(), args.turn, args.sub_round)?,
    };

    for item in env_items {
        let _ = coord.ingest_raw_envelope_value(item);
    }
    let release = coord.release_sub_round()?;

    fs::create_dir_all(&args.out_dir).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not create {}: {e}", args.out_dir.display()),
            redact_ref,
        ))
    })?;
    for batch in &release.batches {
        let out_file = args.out_dir.join(format!(
            "turn-{:02}-sub-{:02}-seat-{}-{}.whispers.txt",
            release.turn, release.sub_round, batch.recipient_seat, batch.recipient_guild
        ));
        let mut content = batch.rendered_frames.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        write_atomic_bytes(&out_file, content.as_bytes()).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not write {}: {e}", out_file.display()),
                redact_ref,
            ))
        })?;
    }
    let report_path = args.out_dir.join("whisper-tick-report.json");
    let report_pretty = serde_json::to_string_pretty(&release)
        .map_err(|e| RelayError::Io(format!("failed to serialize whisper tick report: {e}")))?;
    write_atomic_bytes(&report_path, report_pretty.as_bytes()).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not write {}: {e}", report_path.display()),
            redact_ref,
        ))
    })?;

    if let (Some(game_dir), Some(day), Some(batna_path)) =
        (&args.game_dir, &args.day, &args.batna_file)
    {
        let batna_raw = fs::read_to_string(batna_path).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not read {}: {e}", batna_path.display()),
                redact_ref,
            ))
        })?;
        if batna_raw.trim().is_empty() {
            return Err(RelayError::Usage(
                "--batna-file must contain non-empty fallback text".to_owned(),
            ));
        }
        let to_seat_dir = game_dir.join("to-seat");
        fs::create_dir_all(&to_seat_dir).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not create {}: {e}", to_seat_dir.display()),
                redact_ref,
            ))
        })?;
        for batch in &release.batches {
            let neg = batch_to_negotiation_inputs(batch, &batna_raw)?;
            let neg_path = to_seat_dir.join(format!(
                "day-{day}-act-{}.negotiation.json",
                batch.recipient_guild
            ));
            let neg_json = serde_json::to_string_pretty(&neg).map_err(|e| {
                RelayError::Io(format!("failed to serialize negotiation JSON: {e}"))
            })?;
            write_atomic_bytes(&neg_path, neg_json.as_bytes()).map_err(|e| {
                RelayError::Io(redact_secrets(
                    &format!("could not write {}: {e}", neg_path.display()),
                    redact_ref,
                ))
            })?;
        }
    }

    if let Some(state_path) = &args.state_file {
        if let Some(parent) = state_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                RelayError::Io(redact_secrets(
                    &format!("could not create {}: {e}", parent.display()),
                    redact_ref,
                ))
            })?;
        }
        let snap_json = serde_json::to_string_pretty(&coord.to_snapshot())
            .map_err(|e| RelayError::Io(format!("failed to serialize whisper state: {e}")))?;
        write_atomic_bytes(state_path, snap_json.as_bytes()).map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not write {}: {e}", state_path.display()),
                redact_ref,
            ))
        })?;
    }

    if log_level != LogLevel::Silent {
        let compact = serde_json::to_string(&release)
            .map_err(|e| RelayError::Io(format!("failed to serialize whisper tick report: {e}")))?;
        let _ = writeln!(stdout, "WHISPER_TICK_REPORT: {compact}");
    }

    Ok(CliRunOutcome::WhisperTickOk)
}

struct TempPrebookDir {
    root: PathBuf,
}

impl TempPrebookDir {
    fn create() -> Result<Self, RelayError> {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..1024 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("league-relay-prebook-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { root: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(RelayError::Io(format!(
                        "could not create temporary prebook-check dir {}: {e}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(RelayError::Io(
            "could not allocate unique temporary prebook-check directory".to_owned(),
        ))
    }
}

impl Drop for TempPrebookDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn resolve_local_schema_ref<'a>(
    root_schema: &'a serde_json::Value,
    ref_str: &str,
) -> Option<&'a serde_json::Value> {
    let pointer = ref_str.strip_prefix('#')?;
    root_schema.pointer(pointer)
}

fn synthesize_mock_value_for_schema(
    schema: &serde_json::Value,
    root_schema: &serde_json::Value,
    pad_key: &str,
    is_root_pad_field: bool,
    depth: usize,
) -> serde_json::Value {
    if is_root_pad_field || depth > 16 {
        return serde_json::Value::String(String::new());
    }
    let Some(obj) = schema.as_object() else {
        return serde_json::json!({});
    };
    if let Some(ref_s) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(target) = resolve_local_schema_ref(root_schema, ref_s)
    {
        return synthesize_mock_value_for_schema(target, root_schema, pad_key, false, depth + 1);
    }
    if let Some(c) = obj.get("const") {
        return c.clone();
    }
    if let Some(arr) = obj.get("enum").and_then(|v| v.as_array())
        && let Some(first) = arr.first()
    {
        return first.clone();
    }
    for branch_kw in ["anyOf", "oneOf"] {
        if let Some(arr) = obj.get(branch_kw).and_then(|v| v.as_array())
            && let Some(first) = arr.first()
        {
            return synthesize_mock_value_for_schema(first, root_schema, pad_key, false, depth + 1);
        }
    }
    let ty = obj.get("type").and_then(|v| v.as_str());
    if ty == Some("object")
        || (ty.is_none() && (obj.contains_key("properties") || obj.contains_key("required")))
    {
        let mut out_map = serde_json::Map::new();
        let props_opt = obj.get("properties").and_then(|v| v.as_object());
        if let Some(req_arr) = obj.get("required").and_then(|v| v.as_array()) {
            for req_k in req_arr.iter().filter_map(|v| v.as_str()) {
                let is_pad = depth == 0 && req_k == pad_key;
                let sub = props_opt
                    .and_then(|p| p.get(req_k))
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"type": "string"}));
                out_map.insert(
                    req_k.to_owned(),
                    synthesize_mock_value_for_schema(&sub, root_schema, pad_key, is_pad, depth + 1),
                );
            }
        }
        return serde_json::Value::Object(out_map);
    }
    match ty {
        Some("array") => serde_json::Value::Array(Vec::new()),
        Some("string") => serde_json::Value::String("ok".to_owned()),
        Some("integer") => serde_json::json!(0),
        Some("number") => serde_json::json!(0.0),
        Some("boolean") => serde_json::Value::Bool(false),
        Some("null") => serde_json::Value::Null,
        _ => serde_json::json!({}),
    }
}

fn build_prebook_mock_responses_json(response_format: Option<&ResponseFormatConfig>) -> String {
    let pad_key = wording_slot("scratchpad_schema_key");
    let pinned_pad_desc = wording_slot("scratchpad_schema_description");
    let make_rule = |when_contains: &str, content: String| {
        serde_json::json!({
            "when_contains": when_contains,
            "status": 200,
            "response": {
                "id": "prebook-mock-1",
                "model": "prebook-mock",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": content
                    }
                }],
                "usage": {
                    "prompt_tokens": 16,
                    "completion_tokens": 8,
                    "total_tokens": 24,
                    "cost": 0.0
                }
            }
        })
    };
    let rules = match response_format {
        Some(rf) if rf.schema_has_scratchpad_property() => {
            let with_pad =
                synthesize_mock_value_for_schema(&rf.schema, &rf.schema, &pad_key, false, 0)
                    .to_string();
            let stripped = rf.without_scratchpad_property();
            let without_pad = synthesize_mock_value_for_schema(
                &stripped.schema,
                &stripped.schema,
                &pad_key,
                false,
                0,
            )
            .to_string();
            vec![
                make_rule(&pinned_pad_desc, with_pad),
                make_rule("", without_pad),
            ]
        }
        Some(rf) => {
            let content =
                synthesize_mock_value_for_schema(&rf.schema, &rf.schema, &pad_key, false, 0)
                    .to_string();
            vec![make_rule("", content)]
        }
        None => vec![make_rule("", "PREBOOK_MOCK_OK\n".to_owned())],
    };
    serde_json::json!({ "rules": rules }).to_string()
}

fn infer_prebook_vm_hosts(seats_path: &std::path::Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(seats_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let entries = if let Some(arr) = val.as_array() {
        arr.as_slice()
    } else if let Some(arr) = val.get("seats").and_then(|s| s.as_array()) {
        arr.as_slice()
    } else {
        return Vec::new();
    };
    let mut hosts = Vec::new();
    for entry in entries {
        if entry.get("backend").and_then(|b| b.as_str()) != Some("local") {
            continue;
        }
        let Some(base_url) = entry.get("base_url").and_then(|u| u.as_str()) else {
            continue;
        };
        let trimmed = base_url.trim();
        let Some(after_scheme) = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
        else {
            continue;
        };
        let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
        let host_part = if let Some(rest) = authority.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if let Ok(ip) = host_part.parse::<std::net::IpAddr>() {
            let is_private_or_ula = match ip {
                std::net::IpAddr::V4(v4) => v4.is_private(),
                std::net::IpAddr::V6(v6) => {
                    v6.to_ipv4_mapped().is_none()
                        && !v6.is_unicast_link_local()
                        && v6.is_unique_local()
                }
            };
            if is_private_or_ula
                && let Ok(norm) = validate_vm_host_allowance(host_part)
                && !hosts.contains(&norm)
            {
                hosts.push(norm);
            }
        }
    }
    hosts
}

fn validate_prebook_act_preview_setup(
    cfg: &TurnConfig,
    diag_sink: &RelayDiagSink,
) -> Result<(), RelayError> {
    if !matches!(
        cfg.preview_tool,
        PreviewToolMode::On | PreviewToolMode::Control
    ) {
        return Ok(());
    }
    let mut act_cfg = cfg.clone();
    act_cfg.round = Round::Act;
    validate_scratchpad_setup(&act_cfg)?;

    let (tool_def, budget_sentence) = match (cfg.preview_tool, cfg.schema_profile) {
        (PreviewToolMode::On, SchemaProfile::Flat) => (
            build_preview_turn_orders_tool_definition(),
            preview_wording_slot("preview_call_budget_sentence"),
        ),
        (PreviewToolMode::On, SchemaProfile::Discriminated) => (
            build_discriminated_preview_turn_orders_tool_definition(),
            preview_wording_slot("preview_call_budget_sentence"),
        ),
        (PreviewToolMode::Control, SchemaProfile::Flat) => (
            build_control_turn_orders_tool_definition(),
            control_wording_slot("preview_call_budget_sentence"),
        ),
        (PreviewToolMode::Control, SchemaProfile::Discriminated) => (
            build_discriminated_control_turn_orders_tool_definition(),
            control_wording_slot("preview_call_budget_sentence"),
        ),
        (PreviewToolMode::Off, _) => return Ok(()),
    };
    let tool_name = tool_def["function"]["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RelayError::SeatConfig(
                "Act-round preview tool definition missing non-empty function.name".to_owned(),
            )
        })?;
    if !tool_def["function"]["parameters"].is_object() {
        return Err(RelayError::SeatConfig(
            "Act-round preview tool definition missing parameters object".to_owned(),
        ));
    }
    if budget_sentence.trim().is_empty() {
        return Err(RelayError::SeatConfig(
            "Act-round preview wording slot 'preview_call_budget_sentence' is empty".to_owned(),
        ));
    }
    let tool_sha256 = canonical_tool_definition_sha256(&tool_def);
    diag_sink.record(LogLevel::Verbose, || {
        format!(
            "prebook_preview_tool_ok mode={} tool_name={tool_name} sha256={tool_sha256}",
            cfg.preview_tool.as_str()
        )
    });
    Ok(())
}

fn redact_prebook_temp_paths(raw: &str, temp_root: &std::path::Path) -> String {
    let mut out = raw.replace(['\r', '\n'], " ");
    let root_native = temp_root.to_string_lossy();
    if !root_native.is_empty() {
        out = out.replace(root_native.as_ref(), "<prebook-temp>");
        let root_slash = root_native.replace('\\', "/");
        if root_slash != root_native {
            out = out.replace(&root_slash, "<prebook-temp>");
        }
    }
    out
}

fn truncate_concise_detail(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn extract_prebook_call_error_summary(
    calls_path: &std::path::Path,
    guild: &str,
    temp_root: &std::path::Path,
    redaction_keys: &[ApiKey],
) -> Option<String> {
    let raw = fs::read_to_string(calls_path).ok()?;
    let mut fallback_outcome: Option<String> = None;
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<CallLogEntry>(trimmed) else {
            continue;
        };
        if entry.guild != guild {
            continue;
        }
        if let Some(err) = entry
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cleaned = redact_prebook_temp_paths(err, temp_root);
            let combined = format!("{}: {cleaned}", entry.outcome);
            let redacted = redact_secrets_multi_with_limit(
                &combined,
                redaction_keys,
                MAX_REDACTION_SCAN_BYTES,
            );
            return Some(truncate_concise_detail(&redacted, 220));
        }
        if fallback_outcome.is_none() && entry.outcome != "OK" && !entry.outcome.is_empty() {
            fallback_outcome = Some(entry.outcome);
        }
    }
    fallback_outcome.map(|o| {
        let cleaned = redact_prebook_temp_paths(&o, temp_root);
        let redacted =
            redact_secrets_multi_with_limit(&cleaned, redaction_keys, MAX_REDACTION_SCAN_BYTES);
        truncate_concise_detail(&redacted, 220)
    })
}

fn format_prebook_seat_failure_detail(
    guild: &str,
    outcome: &SeatOutcome,
    temp_root: &std::path::Path,
    redaction_keys: &[ApiKey],
) -> String {
    let format_call_outcome = |label: &str, calls_path: &std::path::Path| -> String {
        match extract_prebook_call_error_summary(calls_path, guild, temp_root, redaction_keys) {
            Some(summary) => format!("{label} ({summary})"),
            None => format!("{label} (no call error recorded)"),
        }
    };
    let raw = match outcome {
        SeatOutcome::SeatError { detail } => {
            format!(
                "SeatError: {}",
                redact_prebook_temp_paths(detail, temp_root)
            )
        }
        SeatOutcome::NoReply { calls_path, .. } => format_call_outcome("NoReply", calls_path),
        SeatOutcome::CapReached { calls_path, .. } => format_call_outcome("CapReached", calls_path),
        SeatOutcome::CostUnknownRefused { calls_path, .. } => {
            format_call_outcome("CostUnknownRefused", calls_path)
        }
        SeatOutcome::CostOverEstimateRefused { calls_path, .. } => {
            format_call_outcome("CostOverEstimateRefused", calls_path)
        }
        SeatOutcome::Delivered { .. } => "Delivered".to_owned(),
        SeatOutcome::RelayedByHand => "RelayedByHand".to_owned(),
    };
    redact_secrets_multi_with_limit(&raw, redaction_keys, MAX_REDACTION_SCAN_BYTES)
}

#[allow(clippy::too_many_arguments)]
fn run_prebook_check(
    args: PrebookCheckArgs,
    any_forbidden_local_key: bool,
    redaction_keys: &[ApiKey],
    stdout: &mut dyn Write,
    log_level: LogLevel,
    diag_sink: &RelayDiagSink,
    diag_lines: &mut Vec<String>,
) -> Result<CliRunOutcome, RelayError> {
    let redact_ref = redaction_keys.first();
    if any_forbidden_local_key {
        return Err(RelayError::SecretInForbiddenPlace(
            "prebook-check refuses API keys; unset OPENROUTER_API_KEY, OPENAI_API_KEY, VLLM_API_KEY, and LOCAL_API_KEY".to_owned(),
        ));
    }

    let effective_vm_hosts = if args.allowed_vm_hosts.is_empty() {
        infer_prebook_vm_hosts(&args.seats_path)
    } else {
        args.allowed_vm_hosts.clone()
    };

    let seats =
        SeatFile::load_with_allowed_hosts(&args.seats_path, redact_ref, &effective_vm_hosts)?;
    let response_format = match &args.response_schema_path {
        Some(path) => Some(ResponseFormatConfig::load(path, redact_ref)?),
        None => None,
    };

    let temp = TempPrebookDir::create()?;
    let game_dir = temp.root.join("game");
    let to_seat_dir = game_dir.join("to-seat");
    let mock_dir = temp.root.join("mock");
    fs::create_dir_all(&to_seat_dir).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not create {}: {e}", to_seat_dir.display()),
            redact_ref,
        ))
    })?;
    fs::create_dir_all(&mock_dir).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not create {}: {e}", mock_dir.display()),
            redact_ref,
        ))
    })?;

    for seat in &seats.seats {
        let seat_in = to_seat_dir.join(format!("day-01-talk-{}.md", seat.guild));
        fs::write(&seat_in, "PREBOOK CHECK PUBLIC STATE\n").map_err(|e| {
            RelayError::Io(redact_secrets(
                &format!("could not write {}: {e}", seat_in.display()),
                redact_ref,
            ))
        })?;
    }

    let responses_path = mock_dir.join("responses.json");
    fs::write(
        &responses_path,
        build_prebook_mock_responses_json(response_format.as_ref()),
    )
    .map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not write {}: {e}", responses_path.display()),
            redact_ref,
        ))
    })?;

    let (cap_credits, cap_gpu_secs) = if seats.has_local_seat() {
        let sum_gpu: f64 = seats
            .seats
            .iter()
            .filter_map(|s| match &s.backend {
                SeatBackend::Local(l) => Some(l.max_gpu_secs_per_call),
                _ => None,
            })
            .sum();
        (None, Some(sum_gpu * 2.0 + 60.0))
    } else if seats.has_openrouter_seat() {
        let sum_cred: f64 = seats
            .seats
            .iter()
            .filter_map(|s| match &s.backend {
                SeatBackend::Openrouter(o) => Some(o.max_cost_per_call),
                _ => None,
            })
            .sum();
        (Some(sum_cred * 2.0 + 10.0), None)
    } else {
        (None, None)
    };

    let cfg = TurnConfig::new(
        game_dir.clone(),
        "01".to_owned(),
        Round::Talk,
        seats.clone(),
        Some(args.wrapper_path),
        false,
        cap_credits,
    )
    .with_memory_mode(args.memory_mode)
    .with_cap_gpu_secs(cap_gpu_secs)
    .with_response_format(response_format)
    .with_scratchpad(args.scratchpad_requested)
    .with_mixed_scratchpad_arm(seats.mixed_scratchpad_arm || args.mixed_scratchpad_arm)
    .with_allowed_vm_hosts(effective_vm_hosts)
    .with_log_level(log_level)
    .with_preview_tool(args.preview_tool)
    .with_schema_profile(args.schema_profile)
    .with_extra_redaction_keys(redaction_keys.to_vec());

    validate_scratchpad_setup(&cfg)?;
    validate_prebook_act_preview_setup(&cfg, diag_sink)?;

    let turn_res = if seats.has_local_seat() || seats.has_openrouter_seat() {
        let mock_transport = MockDirTransport::load_with_key(&mock_dir, redact_ref)?;
        run_turn_with_diag(&cfg, &mock_transport, redact_ref, Some(diag_sink))
    } else {
        run_turn_with_diag(&cfg, &NoopManualTransport, redact_ref, Some(diag_sink))
    };
    diag_lines.extend(diag_sink.drain_redacted(redaction_keys));
    let summary = turn_res?;

    let setup_raw = fs::read_to_string(game_dir.join("relay/setup.json")).map_err(|e| {
        RelayError::Io(redact_secrets(
            &format!("could not read setup.json after prebook-check: {e}"),
            redact_ref,
        ))
    })?;
    let setup: GameSetupRecord = serde_json::from_str(&setup_raw).map_err(|e| {
        RelayError::CorruptLog(redact_secrets(
            &format!("invalid setup.json after prebook-check: {e}"),
            redact_ref,
        ))
    })?;

    let mut failed_summaries: Vec<String> = Vec::new();
    for (seat_spec, report) in seats.seats.iter().zip(summary.reports.iter()) {
        let backend_label = match seat_spec.backend {
            SeatBackend::Local(_) => "local",
            SeatBackend::Openrouter(_) => "openrouter",
            SeatBackend::File { .. } => "file",
        };
        match &report.outcome {
            SeatOutcome::Delivered { attempts, .. } => {
                if log_level != LogLevel::Silent {
                    let _ = writeln!(
                        stdout,
                        "prebook-check: seat={} backend={backend_label} outcome=OK attempts={attempts}",
                        report.guild
                    );
                }
            }
            SeatOutcome::RelayedByHand => {
                if log_level != LogLevel::Silent {
                    let _ = writeln!(
                        stdout,
                        "prebook-check: seat={} backend={backend_label} outcome=FILE_MANUAL",
                        report.guild
                    );
                }
            }
            _ => {
                let failure_detail = format_prebook_seat_failure_detail(
                    &report.guild,
                    &report.outcome,
                    &temp.root,
                    redaction_keys,
                );
                failed_summaries.push(format!(
                    "seat={} backend={backend_label} ({failure_detail})",
                    report.guild
                ));
                if log_level != LogLevel::Silent {
                    let _ = writeln!(
                        stdout,
                        "prebook-check: seat={} backend={backend_label} outcome=FAILED detail={failure_detail}",
                        report.guild
                    );
                }
            }
        }
    }

    if summary.all_clean() {
        if log_level != LogLevel::Silent {
            let _ = writeln!(
                stdout,
                "prebook-check: OK seats={} wording_arm={} memory_mode={} scratchpad=\"{}\" non_pinned_strings={}",
                seats.seats.len(),
                setup.wording_arm,
                setup.memory_mode,
                setup.scratchpad,
                setup.non_pinned_model_facing_strings.len()
            );
        }
        Ok(CliRunOutcome::PrebookOk)
    } else {
        if failed_summaries.is_empty() {
            failed_summaries.push("one or more seats did not complete cleanly".to_owned());
        }
        Err(RelayError::PrebookCheckFailed {
            detail: failed_summaries.join("; "),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cli_inner<I, S, E>(
    args: I,
    env_key: &Result<ApiKey, RelayError>,
    any_forbidden_local_key: bool,
    redaction_keys: &[ApiKey],
    env_reader: &mut E,
    resolved_error_format: &mut ErrorFormat,
    resolved_log_level: &mut LogLevel,
    diag_lines: &mut Vec<String>,
    stdout: &mut dyn Write,
) -> Result<CliRunOutcome, RelayError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    E: FnMut(&str) -> Option<String>,
{
    let redact_ref = redaction_keys.first();
    let turn_args = match parse_args_with_key(args, redact_ref)? {
        CliCommand::Help => {
            let _ = write!(stdout, "{USAGE_TEXT}");
            return Ok(CliRunOutcome::Help);
        }
        CliCommand::PrebookCheck(p) => {
            *resolved_error_format = p.error_format;
            let effective_log_level = resolve_log_level(p.log_level, env_reader)?;
            *resolved_log_level = effective_log_level;
            set_panic_hook_log_level(effective_log_level);
            let diag_sink = RelayDiagSink::new(effective_log_level);
            return run_prebook_check(
                p,
                any_forbidden_local_key,
                redaction_keys,
                stdout,
                effective_log_level,
                &diag_sink,
                diag_lines,
            );
        }
        CliCommand::WhisperTick(w) => {
            *resolved_error_format = w.error_format;
            let effective_log_level = resolve_log_level(w.log_level, env_reader)?;
            *resolved_log_level = effective_log_level;
            set_panic_hook_log_level(effective_log_level);
            return run_whisper_tick(w, redaction_keys, stdout, effective_log_level);
        }
        CliCommand::RemoteJoin(j) => {
            *resolved_error_format = j.error_format;
            let effective_log_level = resolve_log_level(j.log_level, env_reader)?;
            *resolved_log_level = effective_log_level;
            set_panic_hook_log_level(effective_log_level);
            let diag_sink = RelayDiagSink::new(effective_log_level);
            let res =
                run_remote_ai_join(j, redaction_keys, stdout, effective_log_level, &diag_sink);
            diag_lines.extend(diag_sink.drain_redacted(redaction_keys));
            return res;
        }
        CliCommand::Turn(t) => t,
    };

    *resolved_error_format = turn_args.error_format;
    let effective_log_level = resolve_log_level(turn_args.log_level, env_reader)?;
    *resolved_log_level = effective_log_level;
    set_panic_hook_log_level(effective_log_level);
    let diag_sink = RelayDiagSink::new(effective_log_level);

    let seats = SeatFile::load_with_allowed_hosts(
        &turn_args.seats_path,
        redact_ref,
        &turn_args.allowed_vm_hosts,
    )?;

    if seats.has_local_seat() && any_forbidden_local_key {
        return Err(RelayError::SecretInForbiddenPlace(
            "local transport refuses API keys; unset OPENROUTER_API_KEY, OPENAI_API_KEY, and VLLM_API_KEY so keys never leak into VM logs".to_owned(),
        ));
    }

    let response_format = match &turn_args.response_schema_path {
        Some(path) => Some(ResponseFormatConfig::load(path, redact_ref)?),
        None => None,
    };

    let base_cfg = TurnConfig::new(
        turn_args.game_dir,
        turn_args.day,
        turn_args.round,
        seats.clone(),
        turn_args.wrapper_path,
        turn_args.live,
        turn_args.cap_credits,
    )
    .with_memory_mode(turn_args.memory_mode)
    .with_cap_gpu_secs(turn_args.cap_gpu_secs)
    .with_response_format(response_format)
    .with_scratchpad(turn_args.scratchpad_requested)
    .with_mixed_scratchpad_arm(turn_args.mixed_scratchpad_arm)
    .with_allowed_vm_hosts(turn_args.allowed_vm_hosts.clone())
    .with_log_level(effective_log_level)
    .with_preview_tool(turn_args.preview_tool)
    .with_schema_profile(turn_args.schema_profile)
    .with_extra_redaction_keys(redaction_keys.to_vec());

    validate_scratchpad_setup(&base_cfg)?;

    let turn_res = if let Some(mock_dir) = &turn_args.mock_dir {
        let mock_transport = MockDirTransport::load_with_key(mock_dir, redact_ref)?;
        let mut cfg = base_cfg;
        cfg.live = false;
        run_turn_with_diag(&cfg, &mock_transport, redact_ref, Some(&diag_sink))
    } else if seats.has_local_seat() {
        let local_gate = LocalGate::acquire(
            turn_args.live,
            turn_args.cap_gpu_secs,
            any_forbidden_local_key,
            &turn_args.allowed_vm_hosts,
        )?;
        let cfg = base_cfg.with_cap_gpu_secs(Some(local_gate.cap_gpu_secs()));
        let local_transport = LocalOpenAiTransport::new(local_gate);
        run_turn_with_diag(&cfg, &local_transport, None, Some(&diag_sink))
    } else if turn_args.live || seats.has_openrouter_seat() {
        let gate = LiveGate::acquire(turn_args.live, turn_args.cap_credits, env_key.clone())?;
        let mut cfg = base_cfg;
        cfg.live = true;
        cfg.cap_credits = Some(gate.cap_credits());
        let live_transport = UreqTransport::new(gate);
        run_turn_with_diag(&cfg, &live_transport, redact_ref, Some(&diag_sink))
    } else {
        run_turn_with_diag(
            &base_cfg,
            &NoopManualTransport,
            redact_ref,
            Some(&diag_sink),
        )
    };
    diag_lines.extend(diag_sink.drain_redacted(redaction_keys));
    Ok(CliRunOutcome::Turn(turn_res?))
}

fn parse_turn_pace_preset(raw: &str) -> Result<TurnPacePreset, RelayError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "season" | "season-mode" | "season_mode" => Ok(TurnPacePreset::SeasonMode),
        "live-club" | "live_club" | "live" => Ok(TurnPacePreset::LiveClub),
        _ => Err(RelayError::Usage(
            "--preset must be 'season' or 'live-club'".to_owned(),
        )),
    }
}

fn parse_remote_join_args(
    tokens: &[String],
    has_subcommand: bool,
    redaction_key: Option<&ApiKey>,
    mut error_format: ErrorFormat,
    mut seen_error_format: Option<ErrorFormat>,
    mut log_level: Option<LogLevel>,
) -> Result<CliCommand, RelayError> {
    let mut join_url: Option<String> = None;
    let mut seat: Option<u8> = None;
    let mut save_dir: Option<PathBuf> = None;
    let mut preset: Option<TurnPacePreset> = None;
    let mut allow_loopback_http = false;
    let mut export_replay = false;
    let mut export_replay_path: Option<PathBuf> = None;
    let mut export_transcript = false;
    let mut export_transcript_path: Option<PathBuf> = None;

    let mut idx = usize::from(has_subcommand);
    while idx < tokens.len() {
        let raw_arg = &tokens[idx];
        if matches!(raw_arg.as_str(), "-h" | "--help") {
            return Ok(CliCommand::Help);
        }
        let (flag, inline_val) = match raw_arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw_arg.as_str(), None),
        };
        if is_forbidden_key_flag(flag) || looks_like_cli_secret(raw_arg) {
            return Err(RelayError::SecretInForbiddenPlace(
                "API key must be read from OPENROUTER_API_KEY only, never passed as an argument"
                    .to_owned(),
            ));
        }
        if let Some(step) = try_consume_hygiene_flag(
            flag,
            inline_val,
            tokens,
            idx,
            &mut error_format,
            &mut seen_error_format,
            &mut log_level,
        )? {
            idx += step;
            continue;
        }
        match flag {
            "--join" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                join_url = Some(val.to_owned());
                idx += step;
            }
            "--seat" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                let parsed = val.parse::<u8>().ok().filter(|s| *s < 6).ok_or_else(|| {
                    RelayError::Usage("--seat must be an integer in 0..=5".to_owned())
                })?;
                seat = Some(parsed);
                idx += step;
            }
            "--save-dir" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                save_dir = Some(PathBuf::from(val));
                idx += step;
            }
            "--preset" => {
                let (val, step) = take_flag_value(flag, inline_val, tokens, idx)?;
                preset = Some(parse_turn_pace_preset(val)?);
                idx += step;
            }
            "--allow-loopback-http" => {
                if inline_val.is_some() {
                    return Err(RelayError::Usage(
                        "--allow-loopback-http does not accept a value".to_owned(),
                    ));
                }
                allow_loopback_http = true;
                idx += 1;
            }
            "--export-replay" => {
                export_replay = true;
                if let Some(v) = inline_val {
                    if v.trim().is_empty() {
                        return Err(RelayError::Usage(
                            "--export-replay= path cannot be empty".to_owned(),
                        ));
                    }
                    export_replay_path = Some(PathBuf::from(v));
                }
                idx += 1;
            }
            "--export-transcript" => {
                export_transcript = true;
                if let Some(v) = inline_val {
                    if v.trim().is_empty() {
                        return Err(RelayError::Usage(
                            "--export-transcript= path cannot be empty".to_owned(),
                        ));
                    }
                    export_transcript_path = Some(PathBuf::from(v));
                }
                idx += 1;
            }
            other => {
                if !other.starts_with('-') {
                    return Err(RelayError::Usage(
                        "unexpected positional argument (all options require a '--flag')"
                            .to_owned(),
                    ));
                }
                return Err(RelayError::Usage(format!(
                    "unknown option '{}'",
                    sanitize_flag_name(other, redaction_key)
                )));
            }
        }
    }

    Ok(CliCommand::RemoteJoin(RemoteJoinArgs {
        join_url: join_url
            .ok_or_else(|| RelayError::Usage("missing required --join <table-url>".to_owned()))?,
        seat: seat
            .ok_or_else(|| RelayError::Usage("missing required --seat <0..=5>".to_owned()))?,
        save_dir: save_dir
            .ok_or_else(|| RelayError::Usage("missing required --save-dir <dir>".to_owned()))?,
        preset,
        allow_loopback_http,
        export_replay,
        export_replay_path,
        export_transcript,
        export_transcript_path,
        error_format,
        log_level,
    }))
}

fn select_legal_ai_bundle(
    seat: u8,
    preview: &league_seat_types::PublicPreviewState,
) -> SealedOrderBundle {
    let idx = usize::from(seat);
    let mut candidate = SealedOrderBundle::default();
    if let Some(seat_cfg) = preview.spec.seats.get(idx)
        && let Some(seat_state) = preview.seats.get(idx)
    {
        for (recipe_idx, conv) in seat_cfg.converters.iter().enumerate() {
            let can_run = conv.inputs.iter().all(|&(good_idx, amt)| {
                seat_state
                    .raw
                    .get(usize::from(good_idx))
                    .copied()
                    .unwrap_or(0)
                    >= amt
            });
            if can_run {
                candidate.converter_runs.push(ConverterRunOrder {
                    recipe_idx,
                    runs: 1,
                });
                break;
            }
        }
        for proj in &preview.spec.projects {
            let can_fund = proj.inputs.iter().all(|&(good_idx, amt)| {
                let good = usize::from(good_idx);
                if good_idx == seat {
                    seat_state.refined.get(good).copied().unwrap_or(0) >= amt
                } else {
                    false
                }
            });
            if can_fund {
                candidate.project_deliveries.push(ProjectDeliveryOrder {
                    project_id: proj.id,
                    batches: 1,
                });
                break;
            }
        }
    }
    if preview_seat_bundle(
        preview,
        &AiPreviewRequest {
            seat,
            market_actions: Vec::new(),
            bundle: candidate.clone(),
        },
    )
    .is_ok()
    {
        return candidate;
    }
    SealedOrderBundle::default()
}

fn retry_remote_io_with_backoff<T, F>(
    op_name: &str,
    table_id: Option<league_seat_types::TableId>,
    seat: Option<u8>,
    deadline: Instant,
    diag_sink: &RelayDiagSink,
    mut op: F,
) -> Result<T, RelayError>
where
    F: FnMut() -> Result<T, RelayError>,
{
    let mut backoff = Duration::from_millis(25);
    let max_backoff = Duration::from_secs(2);
    let mut attempt: u32 = 0;
    let table_str = table_id.map_or_else(|| "pending".to_owned(), |id| id.0.to_string());
    let seat_str = seat.map_or_else(|| "none".to_owned(), |s| s.to_string());
    loop {
        match op() {
            Ok(value) => {
                if attempt > 0 {
                    diag_sink.record(LogLevel::Verbose, || {
                        format!(
                            "remote_join {op_name}_recovered table={table_str} seat={seat_str} attempts={}",
                            attempt + 1
                        )
                    });
                }
                return Ok(value);
            }
            Err(RelayError::Io(detail)) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(RelayError::Io(format!(
                        "timed out waiting for remote table {table_str} during {op_name} after transient I/O errors: {detail}"
                    )));
                }
                attempt = attempt.saturating_add(1);
                if attempt == 1 || attempt.is_multiple_of(5) {
                    diag_sink.record(LogLevel::Verbose, || {
                        format!(
                            "remote_join {op_name}_retry table={table_str} seat={seat_str} attempt={} delay_ms={} err={detail}",
                            attempt,
                            backoff.as_millis()
                        )
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(backoff.min(remaining));
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
            Err(non_retryable) => return Err(non_retryable),
        }
    }
}

fn validate_remote_replay_bytes(
    bytes: &[u8],
    info: &RemoteTableInfo,
    eos_table_id: league_seat_types::TableId,
    eos_closed_turn: u8,
    eos_scoreboard: &league_seat_types::FinalScoreboard,
    redaction_key: Option<&ApiKey>,
) -> Result<(), RelayError> {
    let root_val: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| {
        RelayError::CorruptLog(redact_secrets(
            &format!("remote replay JSON parse failed: {e}"),
            redaction_key,
        ))
    })?;
    let obj = root_val
        .as_object()
        .ok_or_else(|| RelayError::CorruptLog("remote replay JSON must be an object".to_owned()))?;

    if let Some(fv) = obj.get("format_version")
        && !fv.is_null()
        && fv.as_u64() != Some(1)
    {
        return Err(RelayError::CorruptLog(format!(
            "unsupported remote replay format_version: {fv}"
        )));
    }

    for required in [
        "spec",
        "mode",
        "seed",
        "beacon_mode",
        "sealed_mandate_deal",
        "mandate_commits",
        "turns",
        "mandate_reveals",
    ] {
        if !obj.contains_key(required) {
            return Err(RelayError::CorruptLog(format!(
                "remote replay JSON missing required field '{required}'"
            )));
        }
    }

    let mode_val = obj
        .get("mode")
        .ok_or_else(|| RelayError::CorruptLog("remote replay missing mode".to_owned()))?;
    let replay_mode: league_seat_types::TableMode = serde_json::from_value(mode_val.clone())
        .map_err(|e| {
            RelayError::CorruptLog(redact_secrets(
                &format!("remote replay invalid mode: {e}"),
                redaction_key,
            ))
        })?;
    if replay_mode != info.mode {
        return Err(RelayError::CorruptLog(format!(
            "remote replay mode {:?} != table mode {:?}",
            replay_mode, info.mode
        )));
    }

    let spec_obj = obj
        .get("spec")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            RelayError::CorruptLog("remote replay 'spec' must be an object".to_owned())
        })?;
    let spec_table_id_val = spec_obj.get("table_id").ok_or_else(|| {
        RelayError::CorruptLog("remote replay 'spec.table_id' missing".to_owned())
    })?;
    let spec_table_id: league_seat_types::TableId =
        serde_json::from_value(spec_table_id_val.clone()).map_err(|e| {
            RelayError::CorruptLog(redact_secrets(
                &format!("remote replay invalid spec.table_id: {e}"),
                redaction_key,
            ))
        })?;
    if spec_table_id != info.table_id || spec_table_id != eos_table_id {
        return Err(RelayError::CorruptLog(format!(
            "remote replay table_id {} != expected table {}",
            spec_table_id.0, info.table_id.0
        )));
    }

    let spec_mode_val = spec_obj
        .get("mode")
        .ok_or_else(|| RelayError::CorruptLog("remote replay 'spec.mode' missing".to_owned()))?;
    let spec_mode: league_seat_types::TableMode = serde_json::from_value(spec_mode_val.clone())
        .map_err(|e| {
            RelayError::CorruptLog(redact_secrets(
                &format!("remote replay invalid spec.mode: {e}"),
                redaction_key,
            ))
        })?;
    if spec_mode != info.mode {
        return Err(RelayError::CorruptLog(format!(
            "remote replay spec.mode {:?} != table mode {:?}",
            spec_mode, info.mode
        )));
    }

    let spec_seat_count = spec_obj
        .get("seat_count")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            RelayError::CorruptLog("remote replay 'spec.seat_count' missing".to_owned())
        })?;
    if spec_seat_count != u64::from(info.seat_count) {
        return Err(RelayError::CorruptLog(format!(
            "remote replay spec.seat_count {spec_seat_count} != table seat_count {}",
            info.seat_count
        )));
    }

    let expected_seats = usize::from(info.seat_count);
    for (label, val) in [
        ("spec.seats", spec_obj.get("seats")),
        ("mandate_commits", obj.get("mandate_commits")),
        ("mandate_reveals", obj.get("mandate_reveals")),
    ] {
        let arr = val.and_then(serde_json::Value::as_array).ok_or_else(|| {
            RelayError::CorruptLog(format!("remote replay '{label}' must be an array"))
        })?;
        if arr.len() != expected_seats {
            return Err(RelayError::CorruptLog(format!(
                "remote replay '{label}' len {} != seat_count {}",
                arr.len(),
                expected_seats
            )));
        }
    }

    let turns = obj
        .get("turns")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            RelayError::CorruptLog("remote replay 'turns' must be an array".to_owned())
        })?;
    if turns.is_empty() || turns.len() != usize::from(eos_closed_turn) {
        return Err(RelayError::CorruptLog(format!(
            "remote replay turns len {} != closed_turn {}",
            turns.len(),
            eos_closed_turn
        )));
    }
    for (idx, turn_val) in turns.iter().enumerate() {
        let expected_turn = u64::try_from(idx + 1).unwrap_or(u64::MAX);
        let logged_turn = turn_val.get("turn").and_then(serde_json::Value::as_u64);
        if logged_turn != Some(expected_turn) {
            return Err(RelayError::CorruptLog(format!(
                "remote replay turn sequence mismatch at index {idx}: expected turn {expected_turn}, found {logged_turn:?}"
            )));
        }
    }

    if let Some(sb_val) = obj.get("scoreboard")
        && !sb_val.is_null()
    {
        let sb: league_seat_types::FinalScoreboard = serde_json::from_value(sb_val.clone())
            .map_err(|e| {
                RelayError::CorruptLog(redact_secrets(
                    &format!("remote replay invalid scoreboard: {e}"),
                    redaction_key,
                ))
            })?;
        if sb != *eos_scoreboard {
            return Err(RelayError::CorruptLog(
                "remote replay scoreboard diverged from server scoreboard".to_owned(),
            ));
        }
    }

    Ok(())
}

fn run_remote_ai_join(
    args: RemoteJoinArgs,
    redaction_keys: &[ApiKey],
    stdout: &mut dyn Write,
    log_level: LogLevel,
    diag_sink: &RelayDiagSink,
) -> Result<CliRunOutcome, RelayError> {
    let redact_ref = redaction_keys.first();
    let deadline = Instant::now() + Duration::from_secs(2_700);
    let client =
        GameTableLoopbackClient::connect_with_options(&args.join_url, args.allow_loopback_http)?;
    let info = retry_remote_io_with_backoff(
        "fetch_table_info",
        None,
        Some(args.seat),
        deadline,
        diag_sink,
        || client.fetch_table_info(),
    )?;
    if let Some(expected_preset) = args.preset
        && info.preset != expected_preset
    {
        return Err(RelayError::IncompatibleSetup(format!(
            "remote table preset {:?} != requested --preset {:?}",
            info.preset, expected_preset
        )));
    }
    let Some(identity) = info.seat_identities.get(usize::from(args.seat)).copied() else {
        return Err(RelayError::SeatConfig(format!(
            "seat {} out of range for seat_count {}",
            args.seat, info.seat_count
        )));
    };
    if identity != SeatIdentity::AiSyndicate {
        return Err(RelayError::SeatConfig(format!(
            "UNDISCLOSED_AI_SEAT_FORBIDDEN: league-relay --join requires SeatIdentity::AiSyndicate on seat {}, found {:?}",
            args.seat, identity
        )));
    }

    let mut keystore = LocalKeyStore::open(&args.save_dir)?;
    let (_pubkey_hex, mut snap) = retry_remote_io_with_backoff(
        "join_seat",
        Some(info.table_id),
        Some(args.seat),
        deadline,
        diag_sink,
        || {
            client.join_seat(
                &mut keystore,
                info.table_id,
                args.seat,
                SeatIdentity::AiSyndicate,
            )
        },
    )?;

    let mut sent_intro_whisper = false;
    let mut seq_by_pair: BTreeMap<(u8, u8), u64> = BTreeMap::new();
    let mut last_logged_progress: Option<(u8, TurnPhase, bool)> = None;

    while snap.end_of_season.is_none() {
        if Instant::now() > deadline {
            return Err(RelayError::Io(format!(
                "timed out waiting for remote table {} to finish season",
                info.table_id.0
            )));
        }
        let Some(ref env) = snap.observation else {
            std::thread::sleep(Duration::from_millis(15));
            snap = retry_remote_io_with_backoff(
                "fetch_state",
                Some(info.table_id),
                Some(args.seat),
                deadline,
                diag_sink,
                || client.fetch_state(&mut keystore, info.table_id, args.seat),
            )?;
            continue;
        };
        let active_turn = env.preview.turn;
        let progress = (
            active_turn,
            env.preview.phase,
            snap.seat_submitted_this_turn,
        );
        if last_logged_progress != Some(progress) {
            last_logged_progress = Some(progress);
            diag_sink.record(LogLevel::Verbose, || {
                format!(
                    "remote_join progress table={} seat={} turn={} phase={:?} submitted={}",
                    info.table_id.0, args.seat, progress.0, progress.1, progress.2
                )
            });
        }
        if env.preview.phase != TurnPhase::TalkAndMarket {
            std::thread::sleep(Duration::from_millis(15));
            snap = retry_remote_io_with_backoff(
                "fetch_state",
                Some(info.table_id),
                Some(args.seat),
                deadline,
                diag_sink,
                || client.fetch_state(&mut keystore, info.table_id, args.seat),
            )?;
            continue;
        }
        if !sent_intro_whisper && active_turn == 1 && info.seat_count >= 2 {
            let recipient = (args.seat + 1) % info.seat_count;
            let seq = seq_by_pair
                .get(&(args.seat, recipient))
                .copied()
                .unwrap_or(0)
                + 1;
            let unsigned = UnsignedWhisperEnvelope {
                table_id: info.table_id,
                turn: active_turn,
                sub_round: snap.whisper_inbox.current_sub_round.max(1),
                sender_seat: args.seat,
                recipient_seat: recipient,
                envelope_seq: seq,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Sell,
                    good: AssetId::Raw(args.seat),
                    whole_units: 1,
                    unit_price_cred: 1_500,
                    domain_id: None,
                },
                untrusted_body: format!(
                    "Syndicate AI seat S{} open to bilateral settlement on turn {active_turn}.",
                    args.seat
                ),
            };
            let signed = keystore.sign_whisper(&unsigned)?;
            match client.submit_whisper(&signed) {
                Ok(()) => {
                    seq_by_pair.insert((args.seat, recipient), seq);
                }
                Err(err) => {
                    diag_sink.record(LogLevel::Verbose, || {
                        format!(
                            "remote_join intro_whisper_failed table={} seat={} recipient={} err={err}",
                            info.table_id.0, args.seat, recipient
                        )
                    });
                }
            }
            sent_intro_whisper = true;
        }
        if !snap.seat_submitted_this_turn {
            let bundle = select_legal_ai_bundle(args.seat, &env.preview);
            snap = retry_remote_io_with_backoff(
                "submit_turn_bundle",
                Some(info.table_id),
                Some(args.seat),
                deadline,
                diag_sink,
                || {
                    client.submit_turn_bundle(
                        &mut keystore,
                        info.table_id,
                        active_turn,
                        args.seat,
                        bundle.clone(),
                    )
                },
            )?;
            continue;
        }
        std::thread::sleep(Duration::from_millis(15));
        snap = retry_remote_io_with_backoff(
            "fetch_state",
            Some(info.table_id),
            Some(args.seat),
            deadline,
            diag_sink,
            || client.fetch_state(&mut keystore, info.table_id, args.seat),
        )?;
    }

    let eos = snap
        .end_of_season
        .as_ref()
        .ok_or_else(|| RelayError::Io("remote season ended without EndOfSeasonData".to_owned()))?;
    diag_sink.record(LogLevel::Verbose, || {
        format!(
            "remote_join completed table={} seat={} closed_turn={}",
            info.table_id.0, args.seat, eos.closed_turn.0
        )
    });

    let mut replay_out = None;
    if args.export_replay {
        let bytes = retry_remote_io_with_backoff(
            "fetch_replay_bytes",
            Some(info.table_id),
            Some(args.seat),
            deadline,
            diag_sink,
            || client.fetch_replay_bytes(),
        )?;
        validate_remote_replay_bytes(
            &bytes,
            &info,
            eos.table_id,
            eos.closed_turn.0,
            &eos.scoreboard,
            redact_ref,
        )?;
        let out_path = args.export_replay_path.clone().unwrap_or_else(|| {
            args.save_dir
                .join(format!("game-{}.replay.json", info.table_id.0))
        });
        write_atomic_bytes(&out_path, &bytes)
            .map_err(|e| RelayError::Io(redact_secrets(&e.to_string(), redact_ref)))?;
        replay_out = Some(out_path);
    }

    let mut transcript_out = None;
    if args.export_transcript {
        let src = retry_remote_io_with_backoff(
            "fetch_transcript_source",
            Some(info.table_id),
            Some(args.seat),
            deadline,
            diag_sink,
            || client.fetch_transcript_source(&mut keystore, info.table_id, args.seat),
        )?;
        let bundle = build_scrubbed_transcript_bundle(&src, None);
        let out_path = args.export_transcript_path.clone().unwrap_or_else(|| {
            args.save_dir.join(format!(
                "game-{}-seat-{}.transcript.json",
                info.table_id.0, args.seat
            ))
        });
        write_scrubbed_transcript_file(&out_path, &bundle)
            .map_err(|e| RelayError::Io(redact_secrets(&e.to_string(), redact_ref)))?;
        transcript_out = Some(out_path);
    }

    if log_level != LogLevel::Silent {
        let _ = writeln!(
            stdout,
            "REMOTE_JOIN_OK table={} seat={} identity=SEAT_AI_SYNDICATE closed_turn={} preset={} early_turns={:?} regent_timeouts={} transcript={} replay={}",
            info.table_id.0,
            args.seat,
            eos.closed_turn.0,
            info.preset.cli_name(),
            snap.early_advanced_turns,
            snap.regent_timeout_turns.len(),
            transcript_out
                .as_ref()
                .map_or_else(|| "none".to_owned(), |p| p.display().to_string()),
            replay_out
                .as_ref()
                .map_or_else(|| "none".to_owned(), |p| p.display().to_string()),
        );
    }
    Ok(CliRunOutcome::RemoteJoinOk)
}

#[cfg(test)]
mod silent_flag_tests {
    use super::*;
    use crate::relay::run_turn;
    use crate::seats::SeatFile;
    use std::path::PathBuf;

    #[test]
    fn play_mode_refuses_silent_communication_flag_and_turn_config() {
        assert!(parse_communication_cli_flag("talk").is_ok());
        assert!(matches!(
            parse_communication_cli_flag("bogus"),
            Err(RelayError::Usage(_))
        ));

        for sub in ["turn", "prebook-check"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(
                ["--error-format", "json", sub, "--communication", "silent"],
                |_| None,
                &mut out,
                &mut err,
            );
            assert_ne!(code, EXIT_OK);
            let err_str = String::from_utf8_lossy(&err);
            assert!(
                err_str.contains("SILENT_MARKET_EVAL_ONLY"),
                "expected SILENT_MARKET_EVAL_ONLY in {err_str}"
            );
        }

        let seats = match SeatFile::from_json_str(
            r#"{"seats":[{"guild":"Foundry","backend":"file","model":"ClubBot"}]}"#,
            None,
        ) {
            Ok(s) => s,
            Err(e) => panic!("parse ClubBot seat: {e}"),
        };
        let cfg = TurnConfig::new(
            PathBuf::from("nonexistent"),
            "01".to_owned(),
            Round::Act,
            seats,
            None,
            false,
            None,
        )
        .with_silent_market(true);
        let err = match run_turn(&cfg, &NoopManualTransport, None) {
            Err(e) => e,
            Ok(_) => panic!("silent_market without eval_mode must refuse"),
        };
        assert_eq!(err.code(), "SILENT_MARKET_EVAL_ONLY");
        assert_eq!(err.exit_code(), EXIT_USER_ERROR);
        assert!(err.hint().contains("league-eval"));
    }

    #[test]
    fn remote_join_cli_parses_presets_transcript_opt_in_and_windows_help() {
        assert!(USAGE_TEXT.contains("--join <table-url>"));
        assert!(USAGE_TEXT.contains("user-owned folder"));
        assert!(USAGE_TEXT.contains("`.league/` inherits its parent folder's permissions"));

        let top_level = parse_args([
            "--join",
            "http://127.0.0.1:7001",
            "--seat",
            "2",
            "--save-dir",
            "/tmp/s2",
            "--preset",
            "season",
        ])
        .unwrap_or_else(|e| panic!("parse top-level --join: {e}"));
        let CliCommand::RemoteJoin(args) = top_level else {
            panic!("expected RemoteJoin");
        };
        assert_eq!(args.join_url, "http://127.0.0.1:7001");
        assert_eq!(args.seat, 2);
        assert_eq!(args.preset, Some(TurnPacePreset::SeasonMode));
        assert!(!args.export_replay);
        assert!(args.export_replay_path.is_none());
        assert!(!args.export_transcript);

        let sub = parse_args([
            "join",
            "--join=http://localhost:7002",
            "--allow-loopback-http",
            "--seat=3",
            "--save-dir=/tmp/s3",
            "--preset=live-club",
            "--export-replay=/tmp/out.replay.json",
            "--export-transcript=/tmp/out.json",
        ])
        .unwrap_or_else(|e| panic!("parse join subcommand: {e}"));
        let CliCommand::RemoteJoin(sub_args) = sub else {
            panic!("expected RemoteJoin");
        };
        assert_eq!(sub_args.preset, Some(TurnPacePreset::LiveClub));
        assert!(sub_args.allow_loopback_http);
        assert!(sub_args.export_replay);
        assert_eq!(
            sub_args.export_replay_path.as_deref(),
            Some(std::path::Path::new("/tmp/out.replay.json"))
        );
        assert!(sub_args.export_transcript);
        assert!(
            parse_args([
                "join",
                "--join=http://127.0.0.1:7002",
                "--allow-loopback-http=1",
                "--seat=3",
                "--save-dir=/tmp/s3",
            ])
            .is_err()
        );
        assert_eq!(
            sub_args.export_transcript_path.as_deref(),
            Some(std::path::Path::new("/tmp/out.json"))
        );

        assert!(
            parse_args([
                "--join",
                "http://127.0.0.1:7001",
                "--seat",
                "7",
                "--save-dir",
                "/tmp/s7"
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--join",
                "http://127.0.0.1:7001",
                "--seat",
                "2",
                "--save-dir",
                "/tmp/s2",
                "--preset",
                "turbo"
            ])
            .is_err()
        );

        // Missing flags & non-loopback refusal via execute_cli
        for bad_exec in [
            vec![
                "--join",
                "http://example.com:7001",
                "--seat",
                "0",
                "--save-dir",
                "/tmp/x",
            ],
            vec!["--join", "http://127.0.0.1:7001", "--seat", "0"],
            vec!["--join", "http://127.0.0.1:7001", "--save-dir", "/tmp/x"],
            vec!["join", "--seat", "0", "--save-dir", "/tmp/x"],
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(bad_exec.iter().copied(), |_| None, &mut out, &mut err);
            assert_eq!(
                code, EXIT_USER_ERROR,
                "expected user error for {bad_exec:?}"
            );
        }

        assert!(matches!(
            parse_args(["join", "--help"]),
            Ok(CliCommand::Help)
        ));
        assert!(parse_args(["join", "--api-key", "secret"]).is_err());
        assert!(
            parse_args([
                "join",
                "--error-format",
                "json",
                "--join",
                "http://127.0.0.1:1",
                "--seat",
                "1",
                "--save-dir",
                "/tmp/a",
                "--export-replay",
                "--export-transcript",
            ])
            .is_ok()
        );
        assert!(
            parse_args([
                "--export-replay",
                "--join",
                "http://127.0.0.1:1",
                "--seat",
                "1",
                "--save-dir",
                "/tmp/a",
            ])
            .is_ok()
        );
        assert!(
            parse_args([
                "join",
                "--join",
                "http://127.0.0.1:1",
                "--seat",
                "1",
                "--save-dir",
                "/tmp/a",
                "--export-replay=",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "join",
                "--join",
                "http://127.0.0.1:1",
                "--seat",
                "1",
                "--save-dir",
                "/tmp/a",
                "--export-transcript=",
            ])
            .is_err()
        );
        assert!(parse_args(["join", "positional"]).is_err());
        assert!(parse_args(["join", "--bogus-flag"]).is_err());

        // Stub table-info refusal checks for preset mismatch, out-of-range seat, and non-AI seat
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;
        let info = crate::RemoteTableInfo {
            table_id: league_seat_types::TableId(77),
            mode: league_seat_types::TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: league_seat_types::TurnPhase::TalkAndMarket,
            seat_identities: vec![
                league_seat_types::SeatIdentity::Human,
                league_seat_types::SeatIdentity::AiSyndicate,
                league_seat_types::SeatIdentity::AiSyndicate,
                league_seat_types::SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                league_seat_types::SeatIdentity::Human,
                league_seat_types::SeatIdentity::AiSyndicate,
                league_seat_types::SeatIdentity::AiSyndicate,
                league_seat_types::SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = crate::encode_remote_table_info_json(&info).unwrap_or_default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("addr: {e}"));
        let th = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut rdr = BufReader::new(&s);
                    loop {
                        let mut l = String::new();
                        if rdr.read_line(&mut l).is_err() || l.trim().is_empty() {
                            break;
                        }
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        info_bytes.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&info_bytes);
                    let _ = s.flush();
                }
            }
        });
        let url = format!("http://{addr}");
        for (seat, preset) in [("1", "live-club"), ("5", "season"), ("0", "season")] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute_cli(
                [
                    "--join",
                    &url,
                    "--seat",
                    seat,
                    "--save-dir",
                    "/tmp/ml_cli",
                    "--preset",
                    preset,
                ],
                |_| None,
                &mut out,
                &mut err,
            );
            assert_ne!(code, EXIT_OK);
        }
        let _ = th.join();
    }

    #[test]
    fn usage_text_and_subcommand_errors_document_all_commands_and_whisper_tick_flags() {
        assert!(
            USAGE_TEXT.starts_with(concat!("league-relay ", env!("CARGO_PKG_VERSION"), " - ")),
            "USAGE_TEXT missing version header: {USAGE_TEXT}"
        );
        for line in USAGE_TEXT.lines() {
            assert!(
                line.chars().count() <= 96,
                "USAGE_TEXT line exceeded 96 cols ({}): {line}",
                line.chars().count()
            );
        }
        for flag in [
            "--table-keys",
            "--envelopes",
            "--out-dir",
            "--table-id",
            "--turn",
            "--sub-round",
            "--state-file",
            "--game-dir",
            "--day",
            "--batna-file",
            "--communication <talk>",
            "--schema-profile <flat|discriminated>",
            "--export-replay[=<file>]",
            "Seats JSON (local overrides):",
            "tool_call_id_format",
            "auto|9char_alnum|verbatim",
            "reasoning.local_reasoning_budget_key",
            "tool_round_max_output_tokens",
            "schema_commit_max_output_tokens",
            "prebook-check validates Act-round setup",
            "Exit codes:",
            "EXIT_OK",
            "EXIT_USER_ERROR",
            "EXIT_RUNTIME_ERROR",
            "PREBOOK_CHECK_FAILED",
            "EXIT_PARTIAL_SUCCESS",
            "EXIT_TURN_LOCKED",
        ] {
            assert!(
                USAGE_TEXT.contains(flag),
                "USAGE_TEXT missing expected option `{flag}`"
            );
        }
        for indented in [
            "\n  league-relay turn ",
            "\n      --seats <file>",
            "\n  --game-dir ",
            "\n                                   optional in `whisper-tick`",
            "\n  tool_call_id_format ",
            "\n  0  ok (EXIT_OK)",
        ] {
            assert!(
                USAGE_TEXT.contains(indented),
                "USAGE_TEXT missing expected indentation `{indented}`"
            );
        }

        for argv in [
            vec![],
            vec!["--verbose"],
            vec!["--unknown-flag"],
            vec!["bogus-subcommand"],
        ] {
            let err = parse_args(argv.iter().copied())
                .err()
                .unwrap_or_else(|| panic!("expected Usage error for {argv:?}"));
            let msg = err.to_string();
            for expected in ["'turn'", "'prebook-check'", "'whisper-tick'", "'join'"] {
                assert!(
                    msg.contains(expected),
                    "error for {argv:?} missing {expected}: {msg}"
                );
            }
        }
    }

    #[test]
    fn retry_remote_io_with_backoff_bounds_deadline_and_validates_replay_payload() {
        let diag = RelayDiagSink::new(LogLevel::Verbose);
        let mut calls = 0u32;
        let recovered = retry_remote_io_with_backoff(
            "join_seat",
            Some(league_seat_types::TableId(42)),
            Some(1),
            Instant::now() + Duration::from_secs(2),
            &diag,
            || {
                calls += 1;
                if calls < 2 {
                    Err(RelayError::Io("transient disconnect".to_owned()))
                } else {
                    Ok("joined")
                }
            },
        )
        .unwrap_or_else(|e| panic!("expected recovery: {e}"));
        assert_eq!(recovered, "joined");
        assert_eq!(calls, 2);

        let mut fast_calls = 0u32;
        let fast_err = retry_remote_io_with_backoff::<(), _>(
            "join_seat",
            Some(league_seat_types::TableId(42)),
            Some(1),
            Instant::now() + Duration::from_secs(2),
            &diag,
            || {
                fast_calls += 1;
                Err(RelayError::SeatConfig("forbidden 403".to_owned()))
            },
        )
        .err()
        .unwrap_or_else(|| panic!("expected immediate SeatConfig failure"));
        assert_eq!(fast_calls, 1);
        assert!(matches!(fast_err, RelayError::SeatConfig(_)));

        let timeout_err = retry_remote_io_with_backoff::<(), _>(
            "submit_turn_bundle",
            Some(league_seat_types::TableId(42)),
            Some(1),
            Instant::now() + Duration::from_millis(35),
            &diag,
            || Err(RelayError::Io("persistent 503".to_owned())),
        )
        .err()
        .unwrap_or_else(|| panic!("expected deadline timeout"));
        assert!(matches!(timeout_err, RelayError::Io(_)));
        assert!(timeout_err.to_string().contains("submit_turn_bundle"));

        let diag_lines = diag.drain_redacted(&[]).join("\n");
        assert!(diag_lines.contains("remote_join join_seat_retry"));
        assert!(diag_lines.contains("remote_join join_seat_recovered"));
        assert!(diag_lines.contains("remote_join submit_turn_bundle_retry"));

        let tid = league_seat_types::TableId(42);
        let info = crate::RemoteTableInfo {
            table_id: tid,
            mode: league_seat_types::TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![SeatIdentity::AiSyndicate; 4],
            initial_seat_identities: vec![SeatIdentity::AiSyndicate; 4],
        };
        let sb = league_seat_types::FinalScoreboard {
            table_id: tid,
            closed_turn: 24,
            standings: Vec::new(),
        };
        let turns: Vec<serde_json::Value> = (1..=24u8)
            .map(|t| serde_json::json!({ "turn": t }))
            .collect();
        let valid = serde_json::to_vec(&serde_json::json!({
            "format_version": 1,
            "spec": {
                "table_id": tid,
                "mode": league_seat_types::TableMode::Game,
                "seat_count": 4,
                "seats": [{}, {}, {}, {}]
            },
            "mode": league_seat_types::TableMode::Game,
            "seed": 1,
            "beacon_mode": "ExternalDrand",
            "sealed_mandate_deal": {},
            "mandate_commits": [null, null, null, null],
            "turns": turns,
            "mandate_reveals": [null, null, null, null],
            "scoreboard": sb
        }))
        .unwrap_or_default();
        assert!(validate_remote_replay_bytes(&valid, &info, tid, 24, &sb, None).is_ok());

        let wrong_sb = league_seat_types::FinalScoreboard {
            table_id: tid,
            closed_turn: 25,
            standings: Vec::new(),
        };
        let diverged = validate_remote_replay_bytes(&valid, &info, tid, 24, &wrong_sb, None);
        assert!(matches!(diverged, Err(RelayError::CorruptLog(_))));
        let bad_json = validate_remote_replay_bytes(b"{corrupt", &info, tid, 24, &sb, None);
        assert!(matches!(bad_json, Err(RelayError::CorruptLog(_))));

        let base_val: serde_json::Value =
            serde_json::from_slice(&valid).unwrap_or(serde_json::Value::Null);
        let mut bad_cases: Vec<(serde_json::Value, &str)> = vec![
            (serde_json::json!(["not-an-object"]), "must be an object"),
            (
                {
                    let mut v = base_val.clone();
                    v["format_version"] = serde_json::json!(2);
                    v
                },
                "unsupported remote replay format_version",
            ),
            (
                {
                    let mut v = base_val.clone();
                    if let Some(o) = v.as_object_mut() {
                        o.remove("turns");
                    }
                    v
                },
                "missing required field 'turns'",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["mode"] = serde_json::json!("NotAMode");
                    v
                },
                "invalid mode",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["mode"] = serde_json::json!(league_seat_types::TableMode::Club);
                    v
                },
                "remote replay mode",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"] = serde_json::json!(42);
                    v
                },
                "'spec' must be an object",
            ),
            (
                {
                    let mut v = base_val.clone();
                    if let Some(s) = v["spec"].as_object_mut() {
                        s.remove("table_id");
                    }
                    v
                },
                "'spec.table_id' missing",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["table_id"] = serde_json::json!("bad-id");
                    v
                },
                "invalid spec.table_id",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["table_id"] = serde_json::json!(999);
                    v
                },
                "table_id 999 != expected table 42",
            ),
            (
                {
                    let mut v = base_val.clone();
                    if let Some(s) = v["spec"].as_object_mut() {
                        s.remove("mode");
                    }
                    v
                },
                "'spec.mode' missing",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["mode"] = serde_json::json!(123);
                    v
                },
                "invalid spec.mode",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["mode"] = serde_json::json!(league_seat_types::TableMode::Club);
                    v
                },
                "spec.mode",
            ),
            (
                {
                    let mut v = base_val.clone();
                    if let Some(s) = v["spec"].as_object_mut() {
                        s.remove("seat_count");
                    }
                    v
                },
                "'spec.seat_count' missing",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["seat_count"] = serde_json::json!(6);
                    v
                },
                "spec.seat_count 6 != table seat_count 4",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["seats"] = serde_json::json!("not-array");
                    v
                },
                "'spec.seats' must be an array",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["spec"]["seats"] = serde_json::json!([{}, {}]);
                    v
                },
                "'spec.seats' len 2 != seat_count 4",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["turns"] = serde_json::json!("not-array");
                    v
                },
                "'turns' must be an array",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["turns"] = serde_json::json!([]);
                    v
                },
                "turns len 0 != closed_turn 24",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["turns"][0]["turn"] = serde_json::json!(9);
                    v
                },
                "turn sequence mismatch at index 0",
            ),
            (
                {
                    let mut v = base_val.clone();
                    v["scoreboard"] = serde_json::json!("bad-scoreboard");
                    v
                },
                "invalid scoreboard",
            ),
        ];
        for (bad_val, expected_sub) in bad_cases.drain(..) {
            let encoded = serde_json::to_vec(&bad_val).unwrap_or_default();
            let res = validate_remote_replay_bytes(&encoded, &info, tid, 24, &sb, None);
            assert!(
                matches!(&res, Err(RelayError::CorruptLog(m)) if m.contains(expected_sub)),
                "expected `{expected_sub}` in {res:?}"
            );
        }
    }

    #[test]
    fn prebook_check_surfaces_seat_failures_in_text_json_and_silent_and_validates_preview_tool() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let seats_path = tmp.path().join("seats.json");
        let wrapper_path = tmp.path().join("wrapper.md");
        let bad_schema_path = tmp.path().join("strict_schema.json");
        let ok_schema_path = tmp.path().join("ok_schema.json");

        std::fs::write(&wrapper_path, "CLEAN PREBOOK WRAPPER\n")
            .unwrap_or_else(|e| panic!("write wrapper: {e}"));
        std::fs::write(
            &seats_path,
            serde_json::json!({
                "seats": [{
                    "guild": "Saltworks",
                    "backend": "local",
                    "base_url": "http://127.0.0.1:8000",
                    "model": "Qwen/Qwen3-14B",
                    "temperature": 0.2,
                    "max_output_tokens": 128,
                    "timeout_secs": 1.0,
                    "max_gpu_secs_per_call": 1.5
                }]
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write seats: {e}"));
        // `minItems: 1` causes `synthesize_mock_value_for_schema` (`[]`) to fail schema validation -> `NoReply`.
        std::fs::write(
            &bad_schema_path,
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["orders"],
                "properties": {
                    "orders": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write bad schema: {e}"));
        std::fs::write(
            &ok_schema_path,
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["orders"],
                "properties": {
                    "orders": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap_or_else(|e| panic!("write ok schema: {e}"));

        // 1. Failing seat in text mode surfaces detail on both stdout and stderr with exit 2.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let rc_text = execute_cli(
            [
                "prebook-check",
                "--seats",
                seats_path.to_str().unwrap_or_default(),
                "--wrapper",
                wrapper_path.to_str().unwrap_or_default(),
                "--response-schema",
                bad_schema_path.to_str().unwrap_or_default(),
            ],
            |_| None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc_text, EXIT_RUNTIME_ERROR);
        let out_s = String::from_utf8_lossy(&out);
        let err_s = String::from_utf8_lossy(&err);
        assert!(
            out_s.contains(
                "prebook-check: seat=Saltworks backend=local outcome=FAILED detail=NoReply"
            )
        );
        assert!(!out_s.contains("calls.jsonl"));
        assert!(!out_s.contains("league-relay-prebook-"));
        assert!(out_s.contains("NO_REPLY"));
        assert!(err_s.contains("PREBOOK_CHECK_FAILED"));
        assert!(err_s.contains("Saltworks"));
        assert!(err_s.contains("NoReply"));
        assert!(!err_s.contains("calls.jsonl"));
        assert!(!err_s.contains("league-relay-prebook-"));
        assert!(err_s.contains("NO_REPLY"));

        // 2. Failing seat under `-q` + `--error-format json` suppresses stdout while still printing JSON error to stderr.
        out.clear();
        err.clear();
        let rc_json_silent = execute_cli(
            [
                "-q",
                "--error-format",
                "json",
                "prebook-check",
                "--seats",
                seats_path.to_str().unwrap_or_default(),
                "--wrapper",
                wrapper_path.to_str().unwrap_or_default(),
                "--response-schema",
                bad_schema_path.to_str().unwrap_or_default(),
            ],
            |_| None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc_json_silent, EXIT_RUNTIME_ERROR);
        assert!(out.is_empty());
        let err_json: serde_json::Value = serde_json::from_slice(&err)
            .unwrap_or_else(|e| panic!("parse json err: {e}: {}", String::from_utf8_lossy(&err)));
        assert_eq!(err_json["code"], "PREBOOK_CHECK_FAILED");
        assert!(
            err_json["message"]
                .as_str()
                .is_some_and(|m| m.contains("Saltworks")
                    && m.contains("NoReply")
                    && m.contains("NO_REPLY")
                    && !m.contains("calls.jsonl")
                    && !m.contains("league-relay-prebook-"))
        );

        // 3. `--preview-tool on` and `control` validate Act-round preview definitions without extra mock replies.
        for mode in ["on", "control"] {
            out.clear();
            err.clear();
            let rc_ok = execute_cli(
                [
                    "-v",
                    "prebook-check",
                    "--seats",
                    seats_path.to_str().unwrap_or_default(),
                    "--wrapper",
                    wrapper_path.to_str().unwrap_or_default(),
                    "--response-schema",
                    ok_schema_path.to_str().unwrap_or_default(),
                    "--preview-tool",
                    mode,
                ],
                |_| None,
                &mut out,
                &mut err,
            );
            assert_eq!(
                rc_ok,
                EXIT_OK,
                "mode={mode} failed: {}",
                String::from_utf8_lossy(&err)
            );
            let verbose_err = String::from_utf8_lossy(&err);
            assert!(verbose_err.contains(&format!("prebook_preview_tool_ok mode={mode}")));
        }
    }

    #[test]
    fn cli_parses_schema_profile_flag_on_turn_and_prebook_check() {
        let default_turn = parse_args([
            "turn",
            "--game-dir",
            "g",
            "--day",
            "01",
            "--round",
            "act",
            "--seats",
            "s.json",
        ])
        .unwrap_or_else(|e| panic!("default turn parse: {e}"));
        let CliCommand::Turn(t_def) = default_turn else {
            panic!("expected Turn");
        };
        assert_eq!(t_def.schema_profile, SchemaProfile::Flat);

        let disc_turn = parse_args([
            "turn",
            "--game-dir",
            "g",
            "--day",
            "01",
            "--round",
            "act",
            "--seats",
            "s.json",
            "--schema-profile",
            "discriminated",
        ])
        .unwrap_or_else(|e| panic!("discriminated turn parse: {e}"));
        let CliCommand::Turn(t_disc) = disc_turn else {
            panic!("expected Turn");
        };
        assert_eq!(t_disc.schema_profile, SchemaProfile::Discriminated);

        let default_prebook =
            parse_args(["prebook-check", "--seats", "s.json", "--wrapper", "w.md"])
                .unwrap_or_else(|e| panic!("default prebook parse: {e}"));
        let CliCommand::PrebookCheck(p_def) = default_prebook else {
            panic!("expected PrebookCheck");
        };
        assert_eq!(p_def.schema_profile, SchemaProfile::Flat);

        let disc_prebook = parse_args([
            "prebook-check",
            "--seats",
            "s.json",
            "--wrapper",
            "w.md",
            "--schema-profile=discriminated",
        ])
        .unwrap_or_else(|e| panic!("discriminated prebook parse: {e}"));
        let CliCommand::PrebookCheck(p_disc) = disc_prebook else {
            panic!("expected PrebookCheck");
        };
        assert_eq!(p_disc.schema_profile, SchemaProfile::Discriminated);

        let bad_err = parse_args([
            "turn",
            "--game-dir",
            "g",
            "--day",
            "01",
            "--round",
            "act",
            "--seats",
            "s.json",
            "--schema-profile",
            "bogus",
        ])
        .err()
        .unwrap_or_else(|| panic!("expected bogus --schema-profile error"));
        assert!(matches!(bad_err, RelayError::Usage(_)));
    }
}
