//! Trusted Club Mode host session wrapper in the `league-tui` binary crate.
//!
//! Owns [`ClubHost`], two-pass hot-seat sequencing, `ClubBot` automation, strict host validation
//! of [`SeatIntent`]s, and generic [`league_seat_types::ScreenLayout`] rendering via `ratatui` without putting any
//! seat view-model logic or forbidden engine symbols into `league-tui`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use league_core::club::host::{ClubPauseCursor, ClubSessionCheckpoint};
use league_core::{
    AiPreviewRequest, ClubBot, ClubHost, EngineError, MarketAction, OrderReveal, PrivateMandate,
    PublicSweepReceipt, SealedOrderBundle, SeasonReplayLog, Seat, SeatIdentity, SeatObservation,
    StructuredError, TableId, ToStructuredError, Turn, TurnPhase, preview_seat_bundle,
    preview_what_if, replay_season, scrub_secret_text,
};
#[cfg(test)]
use league_core::{RevealSalt, SealedEvalSeed, SealedMandateDeal, TableSpec};
use league_gen::{
    GenError, GeneratorConfig, RingTable, SeatCount, SeedPool, TablePurpose, TableSetupOptions,
    generate_ring_table_for_setup, is_reserved_test_seed, ring_table_to_table_spec, seed_pool,
};
use league_relay::{
    GameTableLoopbackClient, LocalKeyStore, RemoteTranscriptSource, SeatSessionPubkey,
    TranscriptRawEntry, TuiScriptOp, TuiScriptReport, UnsignedWhisperEnvelope,
    WhisperLoopbackClient, WhisperRelayCoordinator, WhisperTableConfig,
    build_scrubbed_transcript_bundle, check_whisper_word_limit, delivered_to_received_view,
    load_ledger_proof_file, load_remote_resume_state, load_tui_script_file,
    save_remote_resume_state, write_atomic_bytes, write_scrubbed_transcript_file,
    write_tui_script_report,
};
use league_seat_types::{
    AwaitingRevealProgress, CommodityDisplayMap, ConverterRunOrder, CurtainPinMode,
    CurtainPinPrompt, EndOfSeasonData, LedgerProofView, LobbyCliOverrides, ProjectDeliveryOrder,
    RemoteTableSnapshot, ReplayExportState, SeatIntent, SeatIntentKind, SeatKeyCode, SeatKeyEvent,
    SeatKeyModifiers, SeatScreenView, TableMode, TranscriptExportState, TurnClockDisplay,
    TurnPacePreset, ViewAlign, ViewAxis, ViewColor, ViewLayoutMode, ViewPanel, ViewRow,
    ViewSizeHint, ViewSpan, ViewStyle, ViewTabBar, ViewTable, ViewTableRow, ViewZoneId,
    ViewportSize, WhatIfPreview, WhisperDeskStatus, WhisperInboxSnapshot,
};
use league_seat_ui::{
    EndOfSeasonTab, EndOfSeasonUiState, LobbyAction, LobbyState, PassKind, SeatUiState,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Padding, Paragraph, Row, Table, Wrap,
};

/// Input dead time enforced whenever any Privacy Curtain opens or unlocks so queued or held
/// keystrokes during hand-off or immediately after `[Enter]` do not leak into the Curtain or seat.
pub(crate) const CURTAIN_LIFT_DEAD_TIME: Duration = Duration::from_millis(400);

/// Exit code `0`: clean completion (`SHIP_GATE.md` `:27`).
pub(crate) const EXIT_OK: u8 = 0;
/// Exit code `1`: user, CLI, configuration, or non-TTY error (`SHIP_GATE.md` `:27`).
pub(crate) const EXIT_USER_ERROR: u8 = 1;
/// Exit code `2`: runtime failure (save/load corruption, autosave/I/O error, wedged session, `SHIP_GATE.md` `:27`).
pub(crate) const EXIT_RUNTIME_ERROR: u8 = 2;
/// Exit code `3`: partial success (season finalized cleanly, but replay export or `.seal` cleanup failed, `SHIP_GATE.md` `:27`).
pub(crate) const EXIT_PARTIAL_SUCCESS: u8 = 3;

/// Environment variable selecting default diagnostic log verbosity for `league-tui`.
pub(crate) const LEAGUE_LOG_LEVEL_ENV: &str = "LEAGUE_LOG_LEVEL";
/// Standard environment variable (`https://no-color.org/`) disabling terminal colors when non-empty.
pub(crate) const NO_COLOR_ENV: &str = "NO_COLOR";

/// CLI error output encoding selected via `--error-format` (`SHIP_GATE.md` `:26`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorFormat {
    /// Human-readable single-line redacted [`StructuredError`] text (`default`).
    #[default]
    Text,
    /// Compact machine-readable [`StructuredError`] JSON on `stderr`.
    Json,
}

impl ErrorFormat {
    /// Parses `"text"` or `"json"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, TuiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(TuiError::InvalidUsage(
                "--error-format must be 'text' or 'json'".to_owned(),
            )),
        }
    }

    /// Returns the lowercase wire label (`"text"` or `"json"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }

    /// Formats `err` on `stderr` in either scrubbed plain text or compact [`StructuredError`] JSON.
    #[must_use]
    pub(crate) fn format_line(self, err: &StructuredError) -> String {
        match self {
            Self::Text => format!("error: {}", err.format_text()),
            Self::Json => err.to_json_string().unwrap_or_else(|_| {
                format!(
                    "{{\"code\":\"{}\",\"message\":\"{}\",\"hint\":\"{}\",\"retryable\":{}}}",
                    err.code,
                    scrub_secret_text(&err.message).replace('"', "'"),
                    err.hint.replace('"', "'"),
                    err.retryable
                )
            }),
        }
    }
}

/// Diagnostic log verbosity level for `league-tui` (`SHIP_GATE.md` `:40`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// Suppress non-error diagnostics while still printing scrubbed fatal errors after restore.
    Silent = 0,
    /// Default level: lifecycle start/exit summary lines after terminal restore.
    #[default]
    Normal = 1,
    /// Adds turn/pass transitions and clock configuration diagnostics after terminal restore.
    Verbose = 2,
    /// Adds Curtain hand-off state diagnostics and unlocks redacted panic backtraces (`SHIP_GATE.md` `:28`).
    Debug = 3,
}

impl LogLevel {
    /// Parses `"silent"`, `"normal"`, `"verbose"`, or `"debug"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, TuiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "silent" => Ok(Self::Silent),
            "normal" => Ok(Self::Normal),
            "verbose" => Ok(Self::Verbose),
            "debug" => Ok(Self::Debug),
            _ => Err(TuiError::InvalidUsage(
                "--log-level must be 'silent', 'normal', 'verbose', or 'debug'".to_owned(),
            )),
        }
    }

    /// Returns the lowercase CLI label (`"silent"`, `"normal"`, `"verbose"`, or `"debug"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Normal => "normal",
            Self::Verbose => "verbose",
            Self::Debug => "debug",
        }
    }

    pub(crate) const fn as_u8(self) -> u8 {
        match self {
            Self::Silent => 0,
            Self::Normal => 1,
            Self::Verbose => 2,
            Self::Debug => 3,
        }
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Silent,
            2 => Self::Verbose,
            3 => Self::Debug,
            _ => Self::Normal,
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

static PANIC_HOOK_LOG_LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Normal.as_u8());

pub(crate) fn set_panic_hook_log_level(level: LogLevel) {
    PANIC_HOOK_LOG_LEVEL.store(level.as_u8(), Ordering::Release);
}

pub(crate) fn panic_hook_log_level() -> LogLevel {
    LogLevel::from_u8(PANIC_HOOK_LOG_LEVEL.load(Ordering::Acquire))
}

const SEALED_TUI_KEY_MARKERS: [&str; 11] = [
    "seat_pins",
    "session_seat_pins",
    "seat_notes",
    "session_seat_notes",
    "pending_bundles",
    "preimage_secret",
    "reveal_salt",
    "private_mandate",
    "mandate_reveal",
    "sealed_mandate_deal",
    "ed25519_secret_hex",
];

fn scrub_sealed_key_values(input: &str) -> String {
    let mut current = input.to_owned();
    for key in SEALED_TUI_KEY_MARKERS {
        let needle = format!("\"{key}\"");
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0;
        while let Some(rel) = current[cursor..].find(&needle) {
            let start = cursor + rel;
            let after_key = start + needle.len();
            out.push_str(&current[cursor..after_key]);
            let rest = &current[after_key..];
            let trimmed_start = rest.find(':');
            if let Some(colon_rel) = trimmed_start
                && rest[..colon_rel].chars().all(|c| c == ' ')
            {
                let after_colon = after_key + colon_rel + 1;
                out.push_str(&current[after_key..after_colon]);
                let mut val_idx = after_colon;
                while let Some(ch) = current[val_idx..].chars().next()
                    && ch == ' '
                {
                    out.push(ch);
                    val_idx += ch.len_utf8();
                }
                if let Some(ch) = current[val_idx..].chars().next() {
                    if ch == '"' {
                        out.push_str("\"[REDACTED]\"");
                        val_idx += 1;
                        let mut escaped = false;
                        while let Some(c) = current[val_idx..].chars().next() {
                            val_idx += c.len_utf8();
                            if escaped {
                                escaped = false;
                            } else if c == '\\' {
                                escaped = true;
                            } else if c == '"' {
                                break;
                            }
                        }
                        cursor = val_idx;
                        continue;
                    } else if ch == '[' || ch == '{' {
                        let open = ch;
                        let close = if open == '[' { ']' } else { '}' };
                        let mut depth = 0_usize;
                        let mut in_str = false;
                        let mut escaped = false;
                        while let Some(c) = current[val_idx..].chars().next() {
                            val_idx += c.len_utf8();
                            if in_str {
                                if escaped {
                                    escaped = false;
                                } else if c == '\\' {
                                    escaped = true;
                                } else if c == '"' {
                                    in_str = false;
                                }
                            } else if c == '"' {
                                in_str = true;
                            } else if c == open {
                                depth += 1;
                            } else if c == close {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    break;
                                }
                            }
                        }
                        out.push_str("\"[REDACTED]\"");
                        cursor = val_idx;
                        continue;
                    }
                }
            }
            cursor = after_key;
        }
        out.push_str(&current[cursor..]);
        current = out;
    }
    current
}

/// Scrubs credentials, sealed JSON payloads, and raw terminal control sequences so diagnostic
/// logs and panic lines remain safe across all [`LogLevel`]s.
pub(crate) fn scrub_tui_diagnostic_text(raw: &str) -> String {
    let mut scrubbed = scrub_secret_text(raw);
    scrubbed = scrub_sealed_key_values(&scrubbed);
    strip_terminal_controls(&scrubbed)
}

fn scrub_player_alert_jargon(raw: &str) -> String {
    let scrubbed = scrub_tui_diagnostic_text(raw);
    let mut out = String::with_capacity(scrubbed.len());
    let mut cursor = 0usize;
    let bytes = scrubbed.as_bytes();
    while cursor < bytes.len() {
        let b = bytes[cursor];
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = cursor;
            while cursor < bytes.len()
                && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'_')
            {
                cursor += 1;
            }
            let tok = &scrubbed[start..cursor];
            let lower = tok.to_ascii_lowercase();
            let is_ledger_code = (tok.starts_with("tec")
                || tok.starts_with("tem")
                || tok.starts_with("ter")
                || tok.starts_with("tef")
                || tok.starts_with("tel"))
                && tok.len() >= 4
                && tok.as_bytes()[3..]
                    .iter()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || *ch == b'_');
            if is_ledger_code {
                out.push_str("[ledger-code]");
            } else if matches!(lower.as_str(), "xrpl" | "xrp" | "drops" | "faucet") {
                out.push_str("[ledger]");
            } else {
                out.push_str(tok);
            }
        } else if let Some(ch) = scrubbed[cursor..].chars().next() {
            out.push(ch);
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Canonical structured error type for `league-tui` (`SHIP_GATE.md` `:26`).
///
/// Maps cleanly onto the workspace unified `0/1/2/3` exit-code contract (`SHIP_GATE.md` `:27`) and
/// scrubs every human- or machine-readable message before display, JSON encoding, or [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub enum TuiError {
    /// Invalid CLI flag, conflicting option, or invalid `LEAGUE_LOG_LEVEL` (`exit 1`).
    InvalidUsage(String),
    /// Caller attempted to pass PIN digits on the CLI instead of entering them at the Curtain (`exit 1`).
    PinCliForbidden,
    /// Interactive session launched without an attached TTY on stdin/stdout (`exit 1`).
    TtyRequired,
    /// `--resume <PATH>` pointed to a missing or unreadable save target (`exit 1`).
    InvalidResumeTarget(String),
    /// Conflicting or non-empty `--save-dir` target would overwrite another season (`exit 1`).
    SaveDirConflict(StructuredError),
    /// Atomic mid-turn `.save.json` / `.seal` autosave failed and halted the session (`exit 2`).
    AutosaveFailed {
        save_path: PathBuf,
        cause: StructuredError,
    },
    /// Resuming `.save.json` / `.seal` failed due to corruption or seal validation mismatch (`exit 2`).
    SaveLoadFailed(StructuredError),
    /// Terminal backend or event stream I/O failure (`exit 2`).
    TerminalIo(String),
    /// Session wedged on pass-advance failure (`exit 2`).
    SessionHalted(StructuredError),
    /// Season reached `TurnPhase::Completed`, but replay export or `.seal` wipe failed (`exit 3`).
    PostSeasonExportFailed(StructuredError),
}

impl TuiError {
    /// Returns the unified process exit code (`1`, `2`, or `3`) for this [`TuiError`].
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::InvalidUsage(_)
            | Self::PinCliForbidden
            | Self::TtyRequired
            | Self::InvalidResumeTarget(_)
            | Self::SaveDirConflict(_) => EXIT_USER_ERROR,
            Self::AutosaveFailed { .. }
            | Self::SaveLoadFailed(_)
            | Self::TerminalIo(_)
            | Self::SessionHalted(_) => EXIT_RUNTIME_ERROR,
            Self::PostSeasonExportFailed(_) => EXIT_PARTIAL_SUCCESS,
        }
    }
}

impl ToStructuredError for TuiError {
    fn to_structured_error(&self) -> StructuredError {
        match self {
            Self::InvalidUsage(msg) => StructuredError::new(
                "INVALID_USAGE",
                msg,
                "Run `league-tui --help` for usage, precedence, and exit codes.",
                false,
            ),
            Self::PinCliForbidden => StructuredError::new(
                "PIN_CLI_FORBIDDEN",
                "PIN digits must never be passed on the command line or via env vars; pass --pins and enter each seat's 4-digit PIN at its first Curtain",
                "Remove `--pin` and pass `--pins` to set each human seat's PIN interactively at its Curtain.",
                false,
            ),
            Self::TtyRequired => StructuredError::new(
                "TTY_REQUIRED",
                "interactive terminal (TTY) required to launch Club Mode",
                "Re-run in an interactive terminal (or `docker run --rm -it <image>`), or pass `--help` / `--version`.",
                false,
            ),
            Self::InvalidResumeTarget(msg) => StructuredError::new(
                "INVALID_RESUME_TARGET",
                msg,
                "Pass an existing `club-<id>.save.json` file or directory containing one to `--resume <PATH>`.",
                false,
            ),
            Self::SaveDirConflict(err) => StructuredError {
                code: err.code,
                message: scrub_secret_text(&err.message),
                hint: err.hint,
                cause: err.cause.as_deref().map(scrub_secret_text),
                retryable: false,
            },
            Self::AutosaveFailed { save_path, cause } => StructuredError::new(
                "TUI_AUTOSAVE_FAILED",
                format!(
                    "Autosave failed at {}: {}",
                    save_path.display(),
                    cause.message
                ),
                "Verify `--save-dir` exists, is writable, and has free disk space before resuming.",
                true,
            )
            .with_cause(cause.code),
            Self::SaveLoadFailed(err) => StructuredError {
                code: err.code,
                message: scrub_secret_text(&err.message),
                hint: err.hint,
                cause: err.cause.as_deref().map(scrub_secret_text),
                retryable: err.retryable,
            },
            Self::TerminalIo(msg) => StructuredError::new(
                "TUI_TERMINAL_IO",
                msg,
                "Verify interactive terminal state and stream health before re-running.",
                true,
            ),
            Self::SessionHalted(err) => StructuredError {
                code: err.code,
                message: scrub_secret_text(&err.message),
                hint: err.hint,
                cause: err.cause.as_deref().map(scrub_secret_text),
                retryable: err.retryable,
            },
            Self::PostSeasonExportFailed(err) => {
                if matches!(
                    err.code,
                    "TUI_REPLAY_EXPORT_FAILED"
                        | "REPLAY_TARGET_EXISTS"
                        | "TUI_TRANSCRIPT_EXPORT_FAILED"
                ) {
                    StructuredError {
                        code: err.code,
                        message: scrub_secret_text(&err.message),
                        hint: err.hint,
                        cause: err.cause.as_deref().map(scrub_secret_text),
                        retryable: err.retryable,
                    }
                } else {
                    StructuredError::new(
                        "TUI_REPLAY_EXPORT_FAILED",
                        format!("Season finalized cleanly, but replay export failed: {}", err.message),
                        "Check directory permissions/path; `.seal` was kept so replay export can be retried.",
                        true,
                    )
                    .with_cause(err.code)
                }
            }
        }
    }
}

impl fmt::Display for TuiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_structured_error())
    }
}

impl fmt::Debug for TuiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TuiError")
            .field(&self.to_structured_error())
            .finish()
    }
}

impl std::error::Error for TuiError {}

/// Diagnostic logger that suppresses alternate-screen writes while a TUI session is drawn and
/// redacts secrets across all four [`LogLevel`]s (`silent`, `normal`, `verbose`, `debug`).
pub(crate) struct TuiDiagnosticSink {
    level: LogLevel,
    alternate_screen_active: bool,
    buffered_lines: Vec<String>,
    log_file_label: Option<String>,
    log_file_handle: Option<std::sync::Mutex<std::fs::File>>,
    log_file_warned: bool,
}

impl TuiDiagnosticSink {
    pub(crate) fn new(level: LogLevel, log_file: Option<PathBuf>) -> Self {
        let mut buffered_lines = Vec::new();
        let mut log_file_label = None;
        let mut log_file_handle = None;
        let mut log_file_warned = false;
        if let Some(path) = log_file {
            let label = scrub_tui_diagnostic_text(&path.display().to_string());
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => {
                    log_file_handle = Some(std::sync::Mutex::new(file));
                }
                Err(err) => {
                    log_file_warned = true;
                    buffered_lines.push(format!(
                        "[warn] diagnostic log file {label} could not be opened: {}",
                        scrub_tui_diagnostic_text(&err.to_string())
                    ));
                }
            }
            log_file_label = Some(label);
        }
        Self {
            level,
            alternate_screen_active: false,
            buffered_lines,
            log_file_label,
            log_file_handle,
            log_file_warned,
        }
    }

    pub(crate) fn set_alternate_screen_active(&mut self, active: bool) {
        self.alternate_screen_active = active;
    }

    pub(crate) fn emit(&mut self, msg_level: LogLevel, raw_msg: &str) {
        if self.level == LogLevel::Silent || self.level < msg_level {
            return;
        }
        let scrubbed = scrub_tui_diagnostic_text(raw_msg);
        let line = format!("[{}] {scrubbed}", msg_level.as_str());
        if let Some(lock) = &self.log_file_handle {
            let write_err = match lock.lock() {
                Ok(mut file) => writeln!(file, "{line}").and_then(|()| file.flush()).err(),
                Err(_) => Some(std::io::Error::other("diagnostic log file lock poisoned")),
            };
            if let Some(err) = write_err {
                self.log_file_handle = None;
                if !self.log_file_warned {
                    self.log_file_warned = true;
                    let label = self.log_file_label.as_deref().unwrap_or("<log-file>");
                    self.buffered_lines.push(format!(
                        "[warn] diagnostic log file {label} write failed: {}",
                        scrub_tui_diagnostic_text(&err.to_string())
                    ));
                }
            }
        }
        self.buffered_lines.push(line);
    }

    pub(crate) fn flush_after_restore(&mut self, err_out: &mut dyn Write) {
        if self.alternate_screen_active {
            return;
        }
        for line in self.buffered_lines.drain(..) {
            let _ = writeln!(err_out, "{line}");
        }
    }
}

#[cfg(test)]
pub(crate) fn mandate_short_marker(kind: league_core::MandateKind) -> String {
    match kind {
        league_core::MandateKind::MinProjectEquity { target } => {
            format!("MinProjectEquity >={target}")
        }
        league_core::MandateKind::MinRefinedVariety {
            distinct_goods,
            min_each,
        } => format!("MinRefinedVar {distinct_goods}x{min_each}"),
        league_core::MandateKind::MaintainCleanCredit { min_tier } => {
            format!("CleanCredit >= {min_tier:?}")
        }
        league_core::MandateKind::MinActivePartners { min_partners } => {
            format!("ActivePartners >= {min_partners}")
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CurtainPinEntry {
    mode: CurtainPinMode,
    digits: String,
    wrong_tries: u8,
}

impl std::fmt::Debug for CurtainPinEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CurtainPinEntry")
            .field("mode", &self.mode)
            .field("entered_count", &self.digits.len())
            .field("digits", &"<redacted>")
            .field("wrong_tries", &self.wrong_tries)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CurtainState {
    next_seat: Seat,
    space_armed: bool,
    pin_entry: Option<CurtainPinEntry>,
    locked_out_reset: bool,
}

impl CurtainState {
    const fn fresh(next_seat: Seat) -> Self {
        Self {
            next_seat,
            space_armed: false,
            pin_entry: None,
            locked_out_reset: false,
        }
    }
}

fn strip_terminal_controls(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn clip_text_right(text: &str, max_width: usize) -> String {
    let sanitized = strip_terminal_controls(text);
    if max_width == 0 {
        return String::new();
    }
    let count = sanitized.chars().count();
    if count <= max_width {
        return sanitized;
    }
    if max_width == 1 {
        return sanitized.chars().take(1).collect();
    }
    let mut out: String = sanitized.chars().take(max_width - 1).collect();
    out.push('~');
    out
}

fn push_wrapped_plain_rows(rows: &mut Vec<ViewRow>, label: &str, value: &str, max_width: usize) {
    let full = format!("{label}: {value}");
    let chars: Vec<char> = full.chars().collect();
    if chars.is_empty() {
        return;
    }
    let step = max_width.max(16);
    for (idx, chunk) in chars.chunks(step).enumerate() {
        let line: String = chunk.iter().collect();
        if idx == 0 {
            rows.push(ViewRow::from_plain(line));
        } else {
            rows.push(ViewRow::from_plain(format!("  {line}")));
        }
    }
}

fn push_wrapped_export_error_rows(
    rows: &mut Vec<ViewRow>,
    header_label: &str,
    err: &StructuredError,
) {
    rows.push(ViewRow::from_plain(format!(
        "{header_label} [{}]",
        err.code
    )));
    push_wrapped_plain_rows(rows, "Reason", &scrub_secret_text(&err.message), 74);
    if !err.hint.is_empty() {
        push_wrapped_plain_rows(rows, "Hint", &scrub_secret_text(err.hint), 74);
    }
}

fn sync_panel_scroll_total(panel: &mut ViewPanel) {
    let total = panel.rows.len() + panel.table.as_ref().map_or(0, |t| t.rows.len());
    if let Some(scroll) = &mut panel.scroll {
        scroll.total = total;
        scroll.offset = scroll.offset.min(total.saturating_sub(1));
    }
}

/// Converts a host `crossterm` [`KeyEvent`] into a pure seat key event value, dropping
/// `KeyEventKind::Release` and blocking `KeyEventKind::Repeat` on commit/lock/quit keys.
#[must_use]
pub(crate) fn map_crossterm_key(key: KeyEvent) -> Option<SeatKeyEvent> {
    let code = match key.code {
        KeyCode::Char(ch) => SeatKeyCode::Char(ch),
        KeyCode::Enter => SeatKeyCode::Enter,
        KeyCode::Esc => SeatKeyCode::Esc,
        KeyCode::Tab => SeatKeyCode::Tab,
        KeyCode::BackTab => SeatKeyCode::BackTab,
        KeyCode::Backspace => SeatKeyCode::Backspace,
        KeyCode::Delete => SeatKeyCode::Delete,
        KeyCode::Up => SeatKeyCode::Up,
        KeyCode::Down => SeatKeyCode::Down,
        KeyCode::Left => SeatKeyCode::Left,
        KeyCode::Right => SeatKeyCode::Right,
        KeyCode::Home => SeatKeyCode::Home,
        KeyCode::End => SeatKeyCode::End,
        KeyCode::PageUp => SeatKeyCode::PageUp,
        KeyCode::PageDown => SeatKeyCode::PageDown,
        KeyCode::F(n) => SeatKeyCode::F(n),
        _ => SeatKeyCode::Unmapped,
    };
    let mods = SeatKeyModifiers {
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    };
    match key.kind {
        KeyEventKind::Press => Some(SeatKeyEvent::new(code, mods)),
        KeyEventKind::Repeat => {
            if matches!(code, SeatKeyCode::Enter | SeatKeyCode::Esc)
                || (mods.ctrl && matches!(code, SeatKeyCode::Char('l' | 'L' | 'c' | 'C')))
            {
                None
            } else {
                Some(SeatKeyEvent::repeated(code, mods))
            }
        }
        KeyEventKind::Release => None,
    }
}

const fn map_color(color: ViewColor) -> Color {
    match color {
        ViewColor::Reset => Color::Reset,
        ViewColor::Black => Color::Black,
        ViewColor::Red => Color::Red,
        ViewColor::Green => Color::Green,
        ViewColor::Yellow => Color::Yellow,
        ViewColor::Blue => Color::Blue,
        ViewColor::Magenta => Color::Magenta,
        ViewColor::Cyan => Color::Cyan,
        ViewColor::Gray => Color::Gray,
        ViewColor::DarkGray => Color::DarkGray,
        ViewColor::LightRed => Color::LightRed,
        ViewColor::LightGreen => Color::LightGreen,
        ViewColor::LightYellow => Color::LightYellow,
        ViewColor::LightBlue => Color::LightBlue,
        ViewColor::LightMagenta => Color::LightMagenta,
        ViewColor::LightCyan => Color::LightCyan,
        ViewColor::White => Color::White,
        ViewColor::Rgb { r, g, b } => Color::Rgb(r, g, b),
    }
}

fn map_style(style: ViewStyle) -> Style {
    let mut out = Style::default()
        .fg(map_color(style.fg))
        .bg(map_color(style.bg));
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.dim {
        out = out.add_modifier(Modifier::DIM);
    }
    if style.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.underlined {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if style.reversed {
        out = out.add_modifier(Modifier::REVERSED);
    }
    out
}

const fn map_align(align: ViewAlign) -> Alignment {
    match align {
        ViewAlign::Left => Alignment::Left,
        ViewAlign::Center => Alignment::Center,
        ViewAlign::Right => Alignment::Right,
    }
}

const fn map_constraint(hint: ViewSizeHint) -> Constraint {
    match hint {
        ViewSizeHint::Fixed(n) => Constraint::Length(n),
        ViewSizeHint::Min(n) => Constraint::Min(n),
        ViewSizeHint::Percentage(p) => Constraint::Percentage(p),
        ViewSizeHint::Ratio { num, den } => Constraint::Ratio(num, if den == 0 { 1 } else { den }),
    }
}

const fn map_axis(axis: ViewAxis) -> Direction {
    match axis {
        ViewAxis::Vertical => Direction::Vertical,
        ViewAxis::Horizontal => Direction::Horizontal,
    }
}

fn build_tab_bar_lines(area: Rect, tab_bar: &ViewTabBar) -> Vec<Line<'static>> {
    if area.width == 0 || area.height == 0 || tab_bar.tabs.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut line_width = 0_usize;
    let max_width = usize::from(area.width);

    for (idx, item) in tab_bar.tabs.iter().enumerate() {
        let chip = if idx == tab_bar.active_index {
            format!("[{}]", item.label.text)
        } else {
            format!(" {} ", item.label.text)
        };
        let sep_len = usize::from(!lines.last().is_some_and(Vec::is_empty)) * 3;
        if !lines.last().is_some_and(Vec::is_empty)
            && line_width + sep_len + chip.chars().count() > max_width
            && lines.len() < usize::from(area.height)
        {
            lines.push(Vec::new());
            line_width = 0;
        }
        if let Some(current) = lines.last_mut() {
            if !current.is_empty() {
                current.push(Span::raw(" | "));
                line_width += 3;
            }
            let mut st = map_style(item.label.style);
            if idx == tab_bar.active_index {
                st = st.add_modifier(Modifier::BOLD | Modifier::REVERSED);
            } else if !item.enabled {
                if st.fg == Some(Color::DarkGray) {
                    st.fg = Some(Color::Reset);
                }
                st = st.add_modifier(Modifier::DIM);
            }
            let safe_chip = strip_terminal_controls(&chip);
            line_width += safe_chip.chars().count();
            current.push(Span::styled(safe_chip, st));
        }
    }

    lines
        .into_iter()
        .take(usize::from(area.height))
        .map(Line::from)
        .collect()
}

fn build_table_row<'a>(
    row: &ViewTableRow,
    col_widths: &[usize],
    fallback_width: usize,
    selected: bool,
) -> Row<'a> {
    let cells: Vec<Cell<'_>> = row
        .cells
        .iter()
        .enumerate()
        .map(|(col_idx, cell)| {
            let max_w = col_widths.get(col_idx).copied().unwrap_or(fallback_width);
            let total_chars: usize = cell
                .spans
                .iter()
                .map(|sp| strip_terminal_controls(&sp.text).chars().count())
                .sum();
            let spans: Vec<Span<'_>> = if total_chars <= max_w {
                cell.spans
                    .iter()
                    .map(|sp| {
                        let mut st = map_style(sp.style);
                        if selected {
                            st = st.add_modifier(Modifier::REVERSED);
                        }
                        Span::styled(strip_terminal_controls(&sp.text), st)
                    })
                    .collect()
            } else {
                let combined: String = cell.spans.iter().map(|sp| sp.text.as_str()).collect();
                let mut st = cell
                    .spans
                    .first()
                    .map_or_else(Style::default, |sp| map_style(sp.style));
                if selected {
                    st = st.add_modifier(Modifier::REVERSED);
                }
                vec![Span::styled(clip_text_right(&combined, max_w), st)]
            };
            Cell::from(Line::from(spans).alignment(map_align(cell.alignment)))
        })
        .collect();
    let mut r = Row::new(cells);
    if selected {
        r = r.style(map_style(row.style).add_modifier(Modifier::BOLD));
    }
    r
}

fn render_view_table(
    frame: &mut Frame<'_>,
    area: Rect,
    table: &ViewTable,
    skip_rows: usize,
) -> u16 {
    if area.width == 0
        || area.height == 0
        || table.columns.is_empty()
        || skip_rows >= table.rows.len()
    {
        return 0;
    }
    let visible_rows = &table.rows[skip_rows..];
    let has_header = area.height >= 2;
    let desired_rows = if has_header {
        1_usize.saturating_add(visible_rows.len())
    } else {
        1
    };
    let allocated = u16::try_from(desired_rows)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let widths: Vec<Constraint> = table
        .columns
        .iter()
        .map(|c| map_constraint(c.width))
        .collect();
    let table_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: allocated,
    };
    let col_rects = Layout::default()
        .direction(Direction::Horizontal)
        .spacing(1)
        .constraints(widths.clone())
        .split(table_rect);
    let col_widths: Vec<usize> = col_rects.iter().map(|r| usize::from(r.width)).collect();

    if !has_header {
        let target_idx = table
            .selected_row
            .filter(|&sel| sel >= skip_rows && sel < table.rows.len())
            .unwrap_or(skip_rows);
        let selected = table.selected_row == Some(target_idx);
        let row = build_table_row(
            &table.rows[target_idx],
            &col_widths,
            usize::from(area.width),
            selected,
        );
        frame.render_widget(Table::new(vec![row], widths), table_rect);
        return allocated;
    }

    let header_cells: Vec<Cell<'_>> = table
        .columns
        .iter()
        .enumerate()
        .map(|(col_idx, col)| {
            let max_w = col_widths
                .get(col_idx)
                .copied()
                .unwrap_or_else(|| usize::from(area.width));
            let text = clip_text_right(&col.header.text, max_w);
            Cell::from(
                Line::from(Span::styled(
                    text,
                    map_style(col.header.style).add_modifier(Modifier::BOLD),
                ))
                .alignment(map_align(col.alignment)),
            )
        })
        .collect();
    let header = Row::new(header_cells);
    let data_limit = usize::from(allocated.saturating_sub(1));
    let data_rows: Vec<Row<'_>> = visible_rows
        .iter()
        .enumerate()
        .take(data_limit)
        .map(|(rel_idx, row)| {
            let selected = table.selected_row == Some(skip_rows + rel_idx);
            build_table_row(row, &col_widths, usize::from(area.width), selected)
        })
        .collect();
    let widget = Table::new(data_rows, widths).header(header);
    frame.render_widget(widget, table_rect);
    allocated
}

fn panel_overflow_badge(panel: &ViewPanel, content_height: usize) -> Option<String> {
    let scroll = panel.scroll?;
    if scroll.total == 0 || content_height == 0 {
        return None;
    }
    let table_has_header = panel.table.as_ref().is_some_and(|t| {
        !t.columns.is_empty() && scroll.offset < t.rows.len() && content_height >= 2
    });
    let visible_span = if table_has_header {
        content_height.saturating_sub(1).max(1)
    } else {
        content_height
    };
    if scroll.total <= visible_span && scroll.offset == 0 {
        return None;
    }
    let clamped_offset = scroll.offset.min(scroll.total.saturating_sub(1));
    let start = clamped_offset.saturating_add(1);
    let end = clamped_offset
        .saturating_add(visible_span)
        .min(scroll.total);
    if start == end {
        Some(format!(" [{start} / {}] ", scroll.total))
    } else {
        Some(format!(" [{start}-{end} / {}] ", scroll.total))
    }
}

fn render_view_panel_styled(
    frame: &mut Frame<'_>,
    area: Rect,
    panel: &ViewPanel,
    wrap_lines: bool,
    border_kind: BorderType,
    pad_horizontal: u16,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (mut inner, tab_lines, used_tab_rows) = if panel.bordered {
        if area.width < 2 || area.height < 2 {
            return;
        }
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(border_kind)
            .padding(Padding::horizontal(pad_horizontal));
        if let Some(title) = &panel.title {
            block = block.title(Span::styled(
                strip_terminal_controls(&title.text),
                map_style(title.style),
            ));
        }
        let inner_raw = block.inner(area);
        let tab_lines = panel
            .tabs
            .as_ref()
            .map(|tb| build_tab_bar_lines(inner_raw, tb))
            .unwrap_or_default();
        let used_tab_rows = u16::try_from(tab_lines.len())
            .unwrap_or(1)
            .min(inner_raw.height);
        let content_h = usize::from(inner_raw.height.saturating_sub(used_tab_rows));
        if let Some(badge) = panel_overflow_badge(panel, content_h)
            && badge.chars().count().saturating_add(2) <= usize::from(area.width)
        {
            block = block.title_bottom(Line::from(Span::raw(badge)).right_aligned());
        }
        frame.render_widget(block, area);
        (inner_raw, tab_lines, used_tab_rows)
    } else {
        let tab_lines = panel
            .tabs
            .as_ref()
            .map(|tb| build_tab_bar_lines(area, tb))
            .unwrap_or_default();
        let used_tab_rows = u16::try_from(tab_lines.len()).unwrap_or(1).min(area.height);
        (area, tab_lines, used_tab_rows)
    };

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if used_tab_rows > 0 {
        let tab_rect = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: used_tab_rows,
        };
        frame.render_widget(Paragraph::new(Text::from(tab_lines)), tab_rect);
        inner.y = inner.y.saturating_add(used_tab_rows);
        inner.height = inner.height.saturating_sub(used_tab_rows);
    }
    if inner.height == 0 {
        return;
    }

    let offset = panel.scroll.map_or(0, |s| s.offset);
    let row_offset = if let Some(table) = &panel.table {
        let t_len = table.rows.len();
        if offset < t_len {
            let used = render_view_table(frame, inner, table, offset);
            inner.y = inner.y.saturating_add(used);
            inner.height = inner.height.saturating_sub(used);
            0
        } else {
            offset - t_len
        }
    } else {
        offset
    };
    if inner.height == 0 || panel.rows.is_empty() {
        return;
    }

    let lines: Vec<Line<'_>> = panel
        .rows
        .iter()
        .enumerate()
        .skip(row_offset)
        .take(usize::from(inner.height))
        .map(|(idx, row)| {
            let is_selected = panel.selected_row == Some(idx);
            let spans: Vec<Span<'_>> = row
                .spans
                .iter()
                .map(|span| {
                    let mut st = map_style(span.style);
                    if is_selected {
                        st = st.add_modifier(Modifier::REVERSED);
                    }
                    Span::styled(strip_terminal_controls(&span.text), st)
                })
                .collect();
            Line::from(spans)
        })
        .collect();
    let mut paragraph = Paragraph::new(Text::from(lines)).alignment(map_align(panel.alignment));
    if wrap_lines {
        paragraph = paragraph.wrap(Wrap { trim: false });
    }
    frame.render_widget(paragraph, inner);
}

fn extract_alert_right_suffix(right_spans: &[Span<'static>], max_width: usize) -> Option<String> {
    let right_text: String = right_spans.iter().map(|sp| sp.content.as_ref()).collect();
    let tag = if let Some(rest) = right_text.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
        let raw_tag = &right_text[..=close + 1];
        if raw_tag.starts_with("[EDIT WHISPER") {
            "[EDIT WHISPER]"
        } else if raw_tag.starts_with("[EDIT DRAFT") {
            "[EDIT DRAFT]"
        } else if raw_tag.starts_with("[EDIT NOTES") {
            "[EDIT NOTES]"
        } else if raw_tag.chars().count() <= 18 {
            raw_tag
        } else {
            ""
        }
    } else {
        ""
    };
    let keys = if right_text.contains("?:Help") && right_text.contains("q:Quit") {
        "?:Help q:Quit"
    } else if right_text.contains("t(Tab4):Tx | q/Esc:Quit") {
        "t(Tab4):Tx | q/Esc:Quit"
    } else if right_text.contains("q/Esc: Quit") {
        "q/Esc: Quit"
    } else if right_text.contains("q/Esc:Quit") {
        "q/Esc:Quit"
    } else if right_text.contains("q:Quit") {
        "q:Quit"
    } else {
        ""
    };
    if !tag.is_empty() && !keys.is_empty() {
        let with_tag = format!("{tag} {keys}");
        if with_tag.chars().count() + 24 <= max_width {
            Some(with_tag)
        } else {
            Some(keys.to_owned())
        }
    } else if !keys.is_empty() {
        Some(keys.to_owned())
    } else if !tag.is_empty() {
        Some(tag.to_owned())
    } else {
        None
    }
}

fn fit_status_line_to_width(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    let total_chars: usize = spans.iter().map(|sp| sp.content.chars().count()).sum();
    if total_chars <= max_width || max_width == 0 {
        return spans;
    }
    let base_style = spans.first().map_or_else(Style::default, |sp| sp.style);
    let tail_style = spans.last().map_or(base_style, |sp| sp.style);
    let combined: String = spans.iter().map(|sp| sp.content.as_ref()).collect();

    let piped_suffix = if spans.len() >= 2
        && let Some(pipe_pos) = combined.rfind(" | ")
    {
        let after_pipe = &combined[pipe_pos + 3..];
        let looks_like_hint = (after_pipe.contains("?:Help")
            || after_pipe.contains("Ctrl+L:Lock")
            || after_pipe.contains("q/Esc"))
            && (after_pipe.ends_with("q:Quit")
                || after_pipe.ends_with("q/Esc:Quit")
                || after_pipe.ends_with("q/Esc: Quit"));
        if looks_like_hint && after_pipe.chars().count() + 14 <= max_width {
            Some(after_pipe)
        } else {
            None
        }
    } else {
        None
    };

    let matched_suffix = piped_suffix.or_else(|| {
        [
            "?:Help Ctrl+L:Lock q:Quit",
            "Ctrl+L:Lock q:Quit",
            "?:Help q:Quit",
            "t(Tab4):Tx | q/Esc:Quit",
            "q/Esc: Quit",
            "q/Esc:Quit",
            "q:Quit",
        ]
        .into_iter()
        .find(|suffix| combined.ends_with(suffix))
    });

    if let Some(suffix) = matched_suffix {
        let suffix_len = suffix.chars().count();
        if suffix_len >= max_width {
            return vec![Span::styled(clip_text_right(suffix, max_width), tail_style)];
        }
        let keep_prefix = max_width.saturating_sub(suffix_len + 2);
        let mut prefix: String = combined.chars().take(keep_prefix).collect();
        while prefix.ends_with(' ') || prefix.ends_with('|') {
            prefix.pop();
        }
        if prefix.is_empty() {
            return vec![Span::styled(suffix.to_owned(), tail_style)];
        }
        return vec![
            Span::styled(format!("{prefix}… "), base_style),
            Span::styled(suffix.to_owned(), tail_style),
        ];
    }
    vec![Span::styled(
        clip_text_right(&combined, max_width),
        base_style,
    )]
}

fn render_status_line(frame: &mut Frame<'_>, area: Rect, view: &SeatScreenView) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(status) = &view.status_line else {
        return;
    };
    let alert_spans: Option<Vec<Span<'static>>> = status.alert.as_ref().map(|alert| {
        alert
            .spans
            .iter()
            .map(|sp| Span::styled(strip_terminal_controls(&sp.text), map_style(sp.style)))
            .collect()
    });
    let left_spans: Vec<Span<'static>> = status
        .left
        .iter()
        .map(|sp| Span::styled(strip_terminal_controls(&sp.text), map_style(sp.style)))
        .collect();
    let right_spans: Vec<Span<'static>> = status
        .right
        .iter()
        .map(|sp| Span::styled(strip_terminal_controls(&sp.text), map_style(sp.style)))
        .collect();
    let max_width = usize::from(area.width);
    let plain_style = map_style(status.style);

    let lines = if area.height >= 2 {
        let top = if let Some(mut alert) = alert_spans {
            if let Some(suffix) = extract_alert_right_suffix(&right_spans, max_width) {
                alert.push(Span::styled(" | ", plain_style));
                alert.push(Span::styled(suffix, plain_style));
            }
            Line::from(fit_status_line_to_width(alert, max_width))
        } else {
            Line::from(fit_status_line_to_width(right_spans, max_width))
        };
        vec![
            top,
            Line::from(fit_status_line_to_width(left_spans, max_width)),
        ]
    } else {
        let mut combined = Vec::new();
        if let Some(alert) = alert_spans {
            combined.extend(alert);
            if !left_spans.is_empty() {
                combined.push(Span::styled(" | ", plain_style));
                combined.extend(left_spans);
            }
            if let Some(suffix) = extract_alert_right_suffix(&right_spans, max_width) {
                combined.push(Span::styled(" | ", plain_style));
                combined.push(Span::styled(suffix, plain_style));
            }
        } else {
            combined.extend(left_spans);
            if !right_spans.is_empty() {
                if !combined.is_empty() {
                    combined.push(Span::styled(" | ", plain_style));
                }
                combined.extend(right_spans);
            }
        }
        vec![Line::from(fit_status_line_to_width(combined, max_width))]
    };

    frame.render_widget(Paragraph::new(Text::from(lines)).style(plain_style), area);
}

/// Draws a plain [`SeatScreenView`] view model emitted by `league-seat-ui` using `ratatui`.
pub(crate) fn draw_screen_view(frame: &mut Frame<'_>, view: &SeatScreenView) {
    let full_area = frame.area();
    frame.render_widget(Clear, full_area);

    if view.layout.mode == ViewLayoutMode::TooSmall || view.layout.bands.is_empty() {
        if let Some(zone) = view.zones.first() {
            render_view_panel_styled(
                frame,
                full_area,
                &zone.panel,
                view.layout.mode == ViewLayoutMode::TooSmall,
                BorderType::Plain,
                0,
            );
        }
        return;
    }

    let band_constraints: Vec<Constraint> = view
        .layout
        .bands
        .iter()
        .map(|band| map_constraint(band.hint))
        .collect();
    let band_rects = Layout::default()
        .direction(Direction::Vertical)
        .constraints(band_constraints)
        .split(full_area);

    for (band_rect, band) in band_rects.iter().copied().zip(view.layout.bands.iter()) {
        if band.zones.is_empty() || band_rect.width == 0 || band_rect.height == 0 {
            continue;
        }
        let zone_constraints: Vec<Constraint> = band
            .zones
            .iter()
            .map(|spec| map_constraint(spec.hint))
            .collect();
        let zone_rects = Layout::default()
            .direction(map_axis(band.axis))
            .constraints(zone_constraints)
            .split(band_rect);

        for (zone_rect, spec) in zone_rects.iter().copied().zip(band.zones.iter()) {
            if spec.zone == ViewZoneId::StatusLine {
                render_status_line(frame, zone_rect, view);
            } else if let Some(panel) = view.zone(spec.zone) {
                let border_kind = if matches!(
                    spec.zone,
                    ViewZoneId::PublicLedger | ViewZoneId::CenterTabs | ViewZoneId::PrivateDrawer
                ) && panel.title.as_ref().is_some_and(|t| t.style.bold)
                {
                    BorderType::Double
                } else {
                    BorderType::Plain
                };
                let wrap_lines = spec.zone == ViewZoneId::CenterTabs;
                render_view_panel_styled(frame, zone_rect, panel, wrap_lines, border_kind, 0);
            }
        }
    }

    if let Some(modal) = &view.modal {
        let w =
            ((u32::from(full_area.width) * u32::from(modal.width_pct.clamp(10, 100))) / 100) as u16;
        let h = ((u32::from(full_area.height) * u32::from(modal.height_pct.clamp(10, 100))) / 100)
            as u16;
        let w = w.max(20.min(full_area.width)).min(full_area.width);
        let h = h.max(6.min(full_area.height)).min(full_area.height);
        let modal_rect = Rect {
            x: full_area.x + full_area.width.saturating_sub(w) / 2,
            y: full_area.y + full_area.height.saturating_sub(h) / 2,
            width: w,
            height: h,
        };
        frame.render_widget(Clear, modal_rect);
        render_view_panel_styled(frame, modal_rect, &modal.panel, true, BorderType::Double, 1);
    }
}

fn host_error(code: &'static str, raw_msg: &str, hint: Option<&'static str>) -> StructuredError {
    StructuredError::new(
        code,
        scrub_secret_text(raw_msg),
        hint.unwrap_or("Submit intents only for the active seat in TalkAndMarket."),
        false,
    )
}

fn scrub_engine_error(err: &EngineError) -> StructuredError {
    let mut s = err.to_structured_error();
    s.message = scrub_secret_text(&s.message);
    s
}

fn extract_revealed_mandates(
    log: &SeasonReplayLog,
    seat_count: usize,
) -> Result<Vec<PrivateMandate>, StructuredError> {
    if log.mandate_reveals.len() != seat_count {
        return Err(host_error(
            "MISSING_MANDATE_REVEAL",
            &format!(
                "expected {seat_count} revealed mandates in finalized log, got {}",
                log.mandate_reveals.len()
            ),
            None,
        ));
    }
    let mut out = Vec::with_capacity(seat_count);
    for (idx, item) in log.mandate_reveals.iter().enumerate() {
        let rev = item.as_ref().ok_or_else(|| {
            host_error(
                "MISSING_MANDATE_REVEAL",
                &format!("seat {idx} mandate reveal missing after finalize"),
                None,
            )
        })?;
        out.push(rev.mandate);
    }
    Ok(out)
}

fn build_end_of_season_data_with_provenance(
    table_id: TableId,
    scoreboard: league_core::FinalScoreboard,
    revealed_mandates: Vec<PrivateMandate>,
    close_predicates: Vec<league_core::SeatStatePredicates>,
    season_metrics: Vec<league_core::SeatSeasonMetrics>,
    public_receipts: Vec<PublicSweepReceipt>,
    predicate_turns: Vec<league_core::TurnPredicateRecord>,
) -> EndOfSeasonData {
    EndOfSeasonData {
        table_id,
        closed_turn: Turn(scoreboard.closed_turn),
        scoreboard,
        revealed_mandates,
        close_predicates,
        season_metrics,
        export_state: ReplayExportState::Ready,
        transcript_export_state: league_seat_types::TranscriptExportState::OffByDefault,
        public_receipts,
        predicate_turns,
    }
}

#[derive(Clone, PartialEq, Eq)]
struct EndOfSeasonSessionState {
    data: EndOfSeasonData,
    ui_state: EndOfSeasonUiState,
    replay_log: SeasonReplayLog,
    export_error: Option<StructuredError>,
    transcript_export_error: Option<StructuredError>,
}

impl EndOfSeasonSessionState {
    fn active_export_error(&self) -> Option<&StructuredError> {
        self.export_error
            .as_ref()
            .or(self.transcript_export_error.as_ref())
    }
}

/// Host session bridging a [`ClubHost`] table to seat-isolated `league-seat-ui` views and
/// executing sequential hot-seat passes (`SubPassA -> begin_cancel_lock -> SubPassB -> Sweep`).
pub struct TuiHostSession {
    host: ClubHost,
    commodities: Option<CommodityDisplayMap>,
    human_seats: Vec<bool>,
    seat_states: Vec<SeatUiState>,
    pending_bundles: Vec<SealedOrderBundle>,
    sub_pass_b_committed: Vec<bool>,
    seat_notes: Vec<String>,
    seat_pins: Vec<Option<String>>,
    pins_enabled: bool,
    last_errors: Vec<Option<StructuredError>>,
    pass: PassKind,
    pass_offset: usize,
    curtain: Option<CurtainState>,
    quit_requested: bool,
    advance_halted_error: Option<StructuredError>,
    autosave_halted_info: Option<(PathBuf, StructuredError)>,
    halted_tui_error: Option<TuiError>,
    autosave_paths: Option<(PathBuf, PathBuf)>,
    resumed_seal_path: Option<PathBuf>,
    end_of_season: Option<EndOfSeasonSessionState>,
    post_season_error: Option<StructuredError>,
    turn_clock_budget_secs: Option<u16>,
    clock_explicitly_untimed: bool,
    no_color: bool,
    screen_reader: bool,
    pending_resume_digest: Vec<bool>,
    active_pass_started_at: Option<Duration>,
    now: Duration,
    curtain_dead_until: Option<Duration>,
    pending_screen_clear: bool,
    pending_input_drain: bool,
    whisper_keystore: Option<LocalKeyStore>,
    whisper_client: Option<WhisperLoopbackClient>,
    last_whisper_poll_at: Option<std::time::Instant>,
    last_whisper_poll_ok_at: Option<std::time::Instant>,
    consecutive_whisper_poll_failures: u32,
    last_whisper_poll_error: Option<String>,
    whisper_poll_recovered_until: Option<std::time::Instant>,
    local_whisper_relay: Option<WhisperRelayCoordinator>,
    local_delivered_whispers: BTreeMap<u8, Vec<league_relay::DeliveredWhisper>>,
    whisper_next_seq: BTreeMap<(u8, u8), u64>,
    whisper_statuses: Vec<Option<WhisperDeskStatus>>,
    whisper_events: Vec<String>,
    registered_pubkeys: BTreeMap<u8, String>,
    #[cfg(test)]
    injected_raw_what_if: Option<WhatIfPreview>,
    #[cfg(test)]
    injected_bot_action: Option<MarketAction>,
    #[cfg(test)]
    observe_seat_calls: std::cell::Cell<usize>,
}

/// Outcome of [`TuiHostSession::poll_whisper_inbox_if_due`] for bounded backoff and diagnostics.
pub(crate) enum WhisperPollOutcome {
    NotDue,
    UpToDate {
        recovered_from_failures: u32,
    },
    Failed {
        err: String,
        consecutive_failures: u32,
    },
}

impl std::fmt::Debug for TuiHostSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TuiHostSession")
            .field("host", &self.host)
            .field("pass", &self.pass)
            .field("pass_offset", &self.pass_offset)
            .field("curtain", &self.curtain)
            .field("pins_enabled", &self.pins_enabled)
            .field("quit_requested", &self.quit_requested)
            .field("is_wedged", &self.is_wedged())
            .field("has_end_of_season", &self.end_of_season.is_some())
            .field("turn_clock_budget_secs", &self.turn_clock_budget_secs)
            .field("clock_explicitly_untimed", &self.clock_explicitly_untimed)
            .field("seat_pins", &"<redacted>")
            .field("seat_notes", &"<redacted>")
            .field("pending_bundles", &"<redacted>")
            .field("seat_states", &"<redacted>")
            .finish()
    }
}

impl TuiHostSession {
    fn from_host(
        host: ClubHost,
        commodities: Option<CommodityDisplayMap>,
        resuming: bool,
    ) -> Result<Self, StructuredError> {
        Self::from_host_with_extra_bot_action(
            host,
            commodities,
            resuming,
            #[cfg(test)]
            None,
        )
    }

    fn from_host_with_extra_bot_action(
        host: ClubHost,
        commodities: Option<CommodityDisplayMap>,
        resuming: bool,
        #[cfg(test)] extra_bot_action: Option<MarketAction>,
    ) -> Result<Self, StructuredError> {
        let n = usize::from(host.seat_count());
        let spec = host.public_spec();
        let human_seats: Vec<bool> = spec
            .seats
            .iter()
            .map(|cfg| cfg.identity == SeatIdentity::Human)
            .collect();
        let ckpt = ClubSessionCheckpoint::load_from_host(&host);
        let pending_bundles = if ckpt.pending_bundles.len() == n {
            ckpt.pending_bundles
        } else {
            vec![SealedOrderBundle::default(); n]
        };
        let sub_pass_b_committed = if ckpt.sub_pass_b_committed.len() == n {
            ckpt.sub_pass_b_committed
        } else {
            vec![false; n]
        };
        let seat_notes = if ckpt.seat_notes.len() == n {
            ckpt.seat_notes
        } else {
            vec![String::new(); n]
        };
        let seat_pins = if ckpt.seat_pins.len() == n {
            ckpt.seat_pins
        } else {
            vec![None; n]
        };
        let mut session = Self {
            host,
            commodities,
            human_seats,
            seat_states: vec![SeatUiState::new(); n],
            pending_bundles,
            sub_pass_b_committed,
            seat_notes,
            seat_pins,
            pins_enabled: ckpt.pins_enabled,
            last_errors: vec![None; n],
            pass: PassKind::SubPassA,
            pass_offset: 0,
            curtain: None,
            quit_requested: false,
            advance_halted_error: None,
            autosave_halted_info: None,
            halted_tui_error: None,
            autosave_paths: None,
            resumed_seal_path: None,
            end_of_season: None,
            post_season_error: None,
            turn_clock_budget_secs: ckpt.turn_clock_secs,
            clock_explicitly_untimed: ckpt.untimed,
            no_color: false,
            screen_reader: false,
            pending_resume_digest: vec![false; n],
            active_pass_started_at: None,
            now: Duration::ZERO,
            curtain_dead_until: None,
            pending_screen_clear: false,
            pending_input_drain: false,
            whisper_keystore: None,
            whisper_client: None,
            last_whisper_poll_at: None,
            last_whisper_poll_ok_at: None,
            consecutive_whisper_poll_failures: 0,
            last_whisper_poll_error: None,
            whisper_poll_recovered_until: None,
            local_whisper_relay: None,
            local_delivered_whispers: BTreeMap::new(),
            whisper_next_seq: BTreeMap::new(),
            whisper_statuses: vec![None; n],
            whisper_events: Vec::new(),
            registered_pubkeys: BTreeMap::new(),
            #[cfg(test)]
            injected_raw_what_if: None,
            #[cfg(test)]
            injected_bot_action: extra_bot_action,
            #[cfg(test)]
            observe_seat_calls: std::cell::Cell::new(0),
        };
        if session.host.phase() == TurnPhase::Completed {
            let (scoreboard, replay_log, section, season_metrics) =
                ClubSessionCheckpoint::load_completed_season_artifacts(&session.host)
                    .map_err(|err| scrub_engine_error(&err))?;
            let revealed_mandates = extract_revealed_mandates(&replay_log, n)?;
            let eos_data = build_end_of_season_data_with_provenance(
                session.host.table_id(),
                scoreboard,
                revealed_mandates,
                section.at_close,
                season_metrics,
                session.host.public_receipts().to_vec(),
                section.turns,
            );
            session.end_of_season = Some(EndOfSeasonSessionState {
                data: eos_data,
                ui_state: EndOfSeasonUiState::new(),
                replay_log,
                export_error: None,
                transcript_export_error: None,
            });
        }
        if let Some(cursor) = ckpt.pause_cursor {
            session.pass = if cursor.sub_pass_b {
                PassKind::SubPassB
            } else {
                PassKind::SubPassA
            };
            session.pass_offset = cursor.pass_offset;
            if session.host.phase() == TurnPhase::TalkAndMarket
                && session.human_seats.iter().any(|&h| h)
            {
                if let Some(s) = cursor.curtain_next_seat
                    && usize::from(s) < n
                    && session.human_seats[usize::from(s)]
                    && session.seat_at_offset(session.pass_offset) == Some(Seat(s))
                {
                    session.open_curtain_for_seat(Seat(s));
                } else {
                    session.advance_after_human_lock()?;
                }
            }
        } else if resuming {
            if session.host.phase() == TurnPhase::TalkAndMarket
                && session.human_seats.iter().any(|&h| h)
            {
                session.advance_after_human_lock()?;
            }
        } else if session.host.phase() == TurnPhase::TalkAndMarket
            && session.human_seats.iter().any(|&h| h)
        {
            session.advance_bots_without_curtain()?;
            if session.active_human_seat().is_some() {
                session.active_pass_started_at = Some(session.now);
            }
        }
        Ok(session)
    }

    fn open_curtain_for_seat(&mut self, seat: Seat) {
        self.curtain = Some(CurtainState::fresh(seat));
        self.active_pass_started_at = None;
        self.curtain_dead_until = Some(self.now.saturating_add(CURTAIN_LIFT_DEAD_TIME));
        self.pending_input_drain = true;
        self.pending_screen_clear = true;
    }

    fn record_halt_error(&mut self, err: StructuredError) {
        self.curtain = None;
        self.curtain_dead_until = None;
        self.advance_halted_error = Some(err);
    }

    fn observe_seat_checked(&self, seat: Seat) -> Result<SeatObservation, EngineError> {
        #[cfg(test)]
        self.observe_seat_calls
            .set(self.observe_seat_calls.get().saturating_add(1));
        self.host.observe_seat(seat)
    }

    #[cfg(test)]
    pub(crate) fn reset_observe_seat_calls(&self) {
        self.observe_seat_calls.set(0);
    }

    #[cfg(test)]
    pub(crate) fn observe_seat_call_count(&self) -> usize {
        self.observe_seat_calls.get()
    }

    pub(crate) fn pass_budget_secs(&self) -> Option<u16> {
        let budget_secs = self.turn_clock_budget_secs?;
        let human_count =
            u64::try_from(self.human_seats.iter().filter(|&&h| h).count().max(1)).unwrap_or(1);
        let pct = match self.pass {
            PassKind::SubPassA => 75_u64,
            PassKind::SubPassB => 25_u64,
        };
        let raw = (u64::from(budget_secs) * pct) / (100 * human_count);
        Some(u16::try_from(raw.max(1)).unwrap_or(u16::MAX))
    }

    fn refresh_active_clock_display(&mut self) {
        let Some(active) = self.active_human_seat() else {
            return;
        };
        let idx = usize::from(active.0);
        let display = if let Some(budget_secs) = self.pass_budget_secs() {
            let elapsed_secs = self
                .active_pass_started_at
                .map_or(0_u64, |start| self.now.saturating_sub(start).as_secs());
            let rem =
                u16::try_from(u64::from(budget_secs).saturating_sub(elapsed_secs)).unwrap_or(0);
            TurnClockDisplay::timed(rem, budget_secs)
        } else {
            TurnClockDisplay::untimed()
        };
        self.seat_states[idx].set_clock_display(display);
    }

    /// Enables timed per-turn budgeting (`Some(180..=300)` seconds split 75%/25% across human
    /// seats) or disables the countdown clock (`None` for Untimed Hot-Seat).
    pub(crate) fn configure_turn_clock(&mut self, budget_secs: Option<u16>) {
        self.turn_clock_budget_secs = budget_secs;
        self.clock_explicitly_untimed = budget_secs.is_none();
        if budget_secs.is_some()
            && self.active_human_seat().is_some()
            && self.active_pass_started_at.is_none()
        {
            self.active_pass_started_at = Some(self.now);
        }
        self.refresh_active_clock_display();
    }

    /// Returns whether the session already carries an explicit turn-clock configuration from
    /// `.seal` or caller options.
    pub(crate) const fn has_saved_clock_setting(&self) -> bool {
        self.turn_clock_budget_secs.is_some() || self.clock_explicitly_untimed
    }

    /// Enables optional 4-digit table-local seat PINs at every Curtain; if an active human seat has
    /// no Curtain open yet, opens the Curtain behind dead-time & drain protection.
    pub(crate) fn enable_seat_pins(&mut self) {
        self.pins_enabled = true;
        if self.curtain.is_none()
            && let Some(active) = self.active_human_seat()
        {
            self.open_curtain_for_seat(active);
        }
    }

    fn expire_active_seat_pass(&mut self, seat: Seat) {
        let idx = usize::from(seat.0);
        self.seat_notes[idx] = self.seat_states[idx].notes_draft().to_owned();
        if self.pass == PassKind::SubPassB {
            let staged_non_empty = self.pending_bundles[idx] != SealedOrderBundle::default();
            self.sub_pass_b_committed[idx] = staged_non_empty;
        }
        self.seat_states[idx].clear_for_hand_off();
        self.last_errors[idx] = None;
        self.active_pass_started_at = None;
        self.pending_screen_clear = true;
        self.pass_offset += 1;
        if let Err(err) = self.advance_after_human_lock() {
            self.record_halt_error(err);
        }
    }

    fn curtain_pin_prompt(curtain: &CurtainState) -> CurtainPinPrompt {
        match &curtain.pin_entry {
            Some(entry) => CurtainPinPrompt {
                mode: entry.mode,
                entered_count: u8::try_from(entry.digits.len()).unwrap_or(4),
                failed_attempts: entry.wrong_tries,
                locked_out_reset: curtain.locked_out_reset,
            },
            None => CurtainPinPrompt {
                mode: CurtainPinMode::Inactive,
                entered_count: 0,
                failed_attempts: 0,
                locked_out_reset: curtain.locked_out_reset,
            },
        }
    }

    fn restore_seat_ui_from_host(&mut self, seat: Seat) {
        let idx = usize::from(seat.0);
        let saved_whisper_inbox = self.seat_states[idx].whisper_inbox().clone();
        self.seat_states[idx].clear_for_hand_off();
        self.seat_states[idx].set_whisper_inbox(saved_whisper_inbox);
        if let Some(status) = self.whisper_statuses[idx].clone() {
            self.seat_states[idx].set_whisper_status(Some(status));
        }
        if let Some(pending) = self.pending_resume_digest.get_mut(idx)
            && *pending
        {
            *pending = false;
            self.seat_states[idx].set_resume_digest_open(true);
        }
        let synced = self.pending_bundles[idx].clone();
        self.seat_states[idx].set_staged_bundle(synced);
        let note = self.seat_notes[idx].clone();
        for ch in note.chars() {
            self.seat_states[idx].apply_note_key(SeatKeyEvent::new(
                SeatKeyCode::Char(ch),
                SeatKeyModifiers::NONE,
            ));
        }
        self.refresh_active_clock_display();
        if self.local_whisper_relay.is_some() || self.whisper_client.is_some() {
            self.poll_whisper_inbox();
        }
    }

    fn sync_checkpoint_to_host(&mut self) -> Result<(), StructuredError> {
        let pause_cursor =
            (self.host.phase() == TurnPhase::TalkAndMarket).then(|| ClubPauseCursor {
                sub_pass_b: self.pass == PassKind::SubPassB,
                pass_offset: self.pass_offset,
                curtain_next_seat: self.curtain.as_ref().map(|c| c.next_seat.0),
            });
        ClubSessionCheckpoint::store_on_host(
            &mut self.host,
            ClubSessionCheckpoint {
                pause_cursor,
                pending_bundles: self.pending_bundles.clone(),
                sub_pass_b_committed: self.sub_pass_b_committed.clone(),
                seat_notes: self.seat_notes.clone(),
                seat_pins: self.seat_pins.clone(),
                pins_enabled: self.pins_enabled,
                turn_clock_secs: self.turn_clock_budget_secs,
                untimed: self.clock_explicitly_untimed,
            },
        )
        .map_err(|err| scrub_engine_error(&err))
    }

    fn maybe_autosave(&mut self) -> Result<(), StructuredError> {
        if self.is_wedged() {
            return Ok(());
        }
        if let Some((save_path, seal_path)) = self.autosave_paths.clone()
            && let Err(err) = self.write_save_and_seal(&save_path, &seal_path)
        {
            let tui_err = TuiError::AutosaveFailed {
                save_path: save_path.clone(),
                cause: err,
            };
            let structured = tui_err.to_structured_error();
            self.autosave_halted_info = Some((save_path, structured.clone()));
            self.halted_tui_error = Some(tui_err);
            self.record_halt_error(structured.clone());
            return Err(structured);
        }
        Ok(())
    }

    /// Flushes autosave on clean exit (`quit_requested` or stream EOF) when autosave is enabled,
    /// the session is not wedged, and post-season replay export has not already wiped `.seal`.
    pub(crate) fn flush_autosave_on_exit(&mut self) -> Result<(), StructuredError> {
        if self.is_wedged() || self.autosave_paths.is_none() || self.autosave_halted_info.is_some()
        {
            return Ok(());
        }
        if self.host.phase() == TurnPhase::Completed {
            return Ok(());
        }
        self.maybe_autosave()
    }

    /// Returns the autosave `.save.json` path when autosave is enabled and the session is still
    /// mid-season (`phase != Completed`) and unwedged, so exit diagnostics can print a `--resume` hint.
    #[must_use]
    pub(crate) fn mid_season_autosave_save_path(&self) -> Option<&Path> {
        if self.is_wedged()
            || self.autosave_halted_info.is_some()
            || self.host.phase() == TurnPhase::Completed
        {
            return None;
        }
        self.autosave_paths.as_ref().map(|(save, _)| save.as_path())
    }

    /// Returns the CLI-level [`TuiError`] corresponding to a halted autosave, wedged pass advance,
    /// or post-season export partial failure (`None` on clean exit).
    #[must_use]
    pub fn terminal_tui_error(&self) -> Option<TuiError> {
        if let Some(tui_err) = &self.halted_tui_error {
            return Some(tui_err.clone());
        }
        if let Some(err) = &self.advance_halted_error {
            return Some(TuiError::SessionHalted(err.clone()));
        }
        if self.has_partial_post_season_failure() {
            if let Some(eos) = &self.end_of_season
                && let Some(err) = eos.active_export_error()
            {
                return Some(TuiError::PostSeasonExportFailed(err.clone()));
            }
            if let Some(err) = &self.post_season_error {
                return Some(TuiError::PostSeasonExportFailed(err.clone()));
            }
        }
        None
    }

    /// Public non-secret metadata snapshot formatted for diagnostic logs.
    #[must_use]
    pub fn session_metadata_summary(&self) -> String {
        format!(
            "table=#{} turn={} phase={:?} pass={:?} curtain={}",
            self.host.table_id().0,
            self.host.turn(),
            self.host.phase(),
            self.pass,
            self.curtain.is_some()
        )
    }

    /// Configures automatic `.save.json` / `.seal` checkpointing at every Curtain and Sweep.
    pub(crate) fn enable_autosave(&mut self, save_path: PathBuf, seal_path: PathBuf) {
        self.autosave_paths = Some((save_path, seal_path));
    }

    /// Bootstraps a Club Mode session on the canonical `TableSpec::standard_club_chiral_ring_with_setup`.
    #[cfg(test)]
    pub fn from_standard_setup(
        table_id: TableId,
        seat_count: u8,
        layout_seed: u64,
        bot_tie_seed: u64,
    ) -> Result<Self, StructuredError> {
        let host = ClubHost::from_standard_setup(table_id, seat_count, layout_seed, bot_tie_seed)
            .map_err(|err| scrub_engine_error(&err))?;
        Self::from_host(host, None, false)
    }

    /// Promotes a feasibility-checked `SeedPool::Dev` [`RingTable`] into a live Club Mode session
    /// with its derived [`CommodityDisplayMap`].
    pub fn from_ring_table(
        table: &RingTable,
        table_id: TableId,
        human_seats: &[u8],
        bot_tie_seed: u64,
    ) -> Result<Self, GenError> {
        let (spec, cmap, deal, eval_seed) = ring_table_to_table_spec(table, table_id, human_seats)?;
        let host = ClubHost::new(spec, table.seed, deal, eval_seed, bot_tie_seed)
            .map_err(|err| GenError::InvalidConfig(scrub_secret_text(&err.to_string())))?;
        Self::from_host(host, Some(cmap.to_display_map()), false)
            .map_err(|err| GenError::InvalidConfig(scrub_secret_text(&err.to_string())))
    }

    /// Creates a Club Mode session from explicit [`TableSpec`], [`SealedMandateDeal`], and
    /// [`SealedEvalSeed`] values for deterministic tests.
    #[cfg(test)]
    pub fn from_explicit_setup(
        spec: TableSpec,
        layout_seed: u64,
        commodities: Option<CommodityDisplayMap>,
        mandate_deal: SealedMandateDeal,
        eval_seed: SealedEvalSeed,
        bot_tie_seed: u64,
    ) -> Result<Self, StructuredError> {
        let host = ClubHost::new(spec, layout_seed, mandate_deal, eval_seed, bot_tie_seed)
            .map_err(|err| scrub_engine_error(&err))?;
        Self::from_host(host, commodities, false)
    }

    #[cfg(test)]
    pub(crate) fn from_explicit_mandates_for_test(
        ring: &RingTable,
        table_id: TableId,
        human_seats: &[u8],
        targets: [league_core::Units; 4],
        bonuses: [league_core::Units; 4],
        bot_tie_seed: u64,
    ) -> Result<Self, StructuredError> {
        use league_core::{
            GradedMandateCard, MandateKind, RevealSalt, SealedEvalSeed,
            deal_graded_mandates_with_entropy,
        };
        use league_gen::ring_table_to_table_spec_with_explicit_entropy;

        let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x31_u8 + i; 32])).collect();
        let eval_seed =
            SealedEvalSeed::try_from_bytes([0x63; 32]).map_err(|err| scrub_engine_error(&err))?;
        let (mut spec, cmap, _deal, eval_seed) = ring_table_to_table_spec_with_explicit_entropy(
            ring,
            table_id,
            human_seats,
            [0x44; 32],
            &salts,
            eval_seed,
        )
        .map_err(|err| err.to_structured_error())?;
        spec.mandate_deck = (0..4)
            .map(|i| GradedMandateCard {
                card_id: u16::try_from(i + 1).unwrap_or(1),
                kind: MandateKind::MinProjectEquity { target: targets[i] },
                difficulty_completion_bps: 5_000,
                bonus_equity: bonuses[i],
            })
            .collect();
        let (commits, deal) =
            deal_graded_mandates_with_entropy(table_id, 4, [0x55; 32], &salts, &spec.mandate_deck)
                .map_err(|err| scrub_engine_error(&err))?;
        spec.dealt_mandate_commits = commits;
        Self::from_explicit_setup(
            spec,
            ring.seed,
            Some(cmap.to_display_map()),
            deal,
            eval_seed,
            bot_tie_seed,
        )
    }

    /// Advances the monotonic session clock (`elapsed` since session loop start), retires expired
    /// post-Curtain dead time, updates the active seat's header countdown, and locks timed-out
    /// human passes through the Privacy Curtain.
    pub(crate) fn sync_clock(&mut self, elapsed: Duration) {
        self.now = self.now.max(elapsed);
        if self
            .curtain_dead_until
            .is_some_and(|until| self.now >= until)
        {
            self.curtain_dead_until = None;
        }
        let Some(active) = self.active_human_seat() else {
            return;
        };
        if let (Some(budget_secs), Some(started_at)) =
            (self.pass_budget_secs(), self.active_pass_started_at)
            && self.now.saturating_sub(started_at) >= Duration::from_secs(u64::from(budget_secs))
        {
            self.expire_active_seat_pass(active);
            return;
        }
        self.refresh_active_clock_display();
    }

    /// Advances the session clock by `delta` for deterministic tests.
    #[cfg(test)]
    pub fn advance_clock(&mut self, delta: Duration) {
        self.sync_clock(self.now.saturating_add(delta));
    }

    /// Consumes a pending alternate-screen clear request emitted on Curtain open or lift.
    pub(crate) fn take_screen_clear(&mut self) -> bool {
        std::mem::take(&mut self.pending_screen_clear)
    }

    /// Consumes a pending input-queue drain request emitted right as the Curtain lifts.
    pub(crate) fn take_input_drain(&mut self) -> bool {
        std::mem::take(&mut self.pending_input_drain)
    }

    /// Returns whether the session halted on a pass-advance error.
    pub(crate) const fn is_wedged(&self) -> bool {
        self.advance_halted_error.is_some()
    }

    /// Returns the number of seats at the table (`4..=6`).
    #[cfg(test)]
    #[must_use]
    pub const fn seat_count(&self) -> u8 {
        self.host.seat_count()
    }

    /// Returns the active turn number (`1..=32`).
    #[cfg(test)]
    #[must_use]
    pub const fn turn(&self) -> u8 {
        self.host.turn()
    }

    /// Returns the current [`TurnPhase`].
    #[cfg(test)]
    #[must_use]
    pub const fn phase(&self) -> TurnPhase {
        self.host.phase()
    }

    /// Returns the active sub-pass (`SubPassA` or `SubPassB`).
    #[cfg(test)]
    #[must_use]
    pub const fn pass(&self) -> PassKind {
        self.pass
    }

    /// Returns whether the Privacy Curtain is currently displayed between seat hand-offs.
    #[cfg(test)]
    #[must_use]
    pub const fn is_curtain_open(&self) -> bool {
        self.curtain.is_some()
    }

    #[cfg(test)]
    pub(crate) fn turn_reveal_salt_hex(&self, seat: Seat) -> Result<String, EngineError> {
        let salt = ClubSessionCheckpoint::turn_reveal_salt(&self.host, seat)?;
        Ok(salt.0.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Returns whether the current session received a quit request.
    #[must_use]
    pub const fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    /// Returns the seat-safe 30-field live [`PublicSweepReceipt`] history.
    #[cfg(test)]
    #[must_use]
    pub fn public_receipts(&self) -> &[PublicSweepReceipt] {
        self.host.public_receipts()
    }

    /// Returns an immutable reference to `seat`'s host-owned [`SeatUiState`].
    #[cfg(test)]
    #[must_use]
    pub fn seat_ui_state(&self, seat: Seat) -> Option<&SeatUiState> {
        self.seat_states.get(usize::from(seat.0))
    }

    /// Returns the pending [`SealedOrderBundle`] staged for `seat`.
    #[cfg(test)]
    #[must_use]
    pub fn pending_bundle(&self, seat: Seat) -> Option<&SealedOrderBundle> {
        self.pending_bundles.get(usize::from(seat.0))
    }

    /// Returns the seat currently controlling the keyboard (`None` when Curtain is up, season is
    /// closed, a pass advance failed, or quit was requested).
    #[must_use]
    pub fn active_human_seat(&self) -> Option<Seat> {
        if self.curtain.is_some()
            || self.quit_requested
            || self.is_wedged()
            || self.host.phase() != TurnPhase::TalkAndMarket
        {
            return None;
        }
        let s = self.seat_at_offset(self.pass_offset)?;
        if self.human_seats.get(usize::from(s.0)).copied() == Some(true) {
            Some(s)
        } else {
            None
        }
    }

    /// Builds a single [`SeatObservation`] **by value** for `seat`, carrying strictly `seat`'s
    /// own dealt `PrivateMandate` and never rival seats' mandates or hidden engine state.
    #[cfg(test)]
    pub fn build_seat_observation(&self, seat: Seat) -> Result<SeatObservation, EngineError> {
        self.host.observe_seat(seat)
    }

    /// Builds one [`SeatObservation`] **by value** per seat `0..seat_count` in ascending order,
    /// each carrying strictly that seat's own `PrivateMandate`.
    #[cfg(test)]
    pub fn build_all_seat_observations(&self) -> Result<Vec<SeatObservation>, EngineError> {
        let count = self.seat_count();
        let mut out = Vec::with_capacity(usize::from(count));
        for s in 0..count {
            out.push(self.build_seat_observation(Seat(s))?);
        }
        Ok(out)
    }

    /// Runs `TalkAndMarket -> Commit -> Reveal -> sweep_turn` atomically on the host.
    #[cfg(test)]
    pub fn commit_reveal_and_sweep(
        &mut self,
        reveals: &BTreeMap<u8, OrderReveal>,
    ) -> Result<PublicSweepReceipt, EngineError> {
        self.host.commit_and_reveal_all(reveals)?;
        self.host.sweep_turn()
    }

    /// Atomically persists `.save.json` and `.seal` sidecar files on the host, refusing wedged
    /// sessions (`SESSION_WEDGED`).
    pub fn write_save_and_seal(
        &mut self,
        save_path: &Path,
        seal_path: &Path,
    ) -> Result<(), StructuredError> {
        if self.is_wedged() {
            return Err(host_error(
                "SESSION_WEDGED",
                "refused saving a wedged Club session after a pass advance error",
                Some("Resume from the last clean Curtain or Sweep autosave."),
            ));
        }
        self.sync_checkpoint_to_host()?;
        self.host
            .write_save_and_seal(save_path, seal_path)
            .map_err(|err| scrub_engine_error(&err))
    }

    /// Reloads a persisted Club Mode host session from `.save.json` and `.seal`, restoring any
    /// paused pass/Curtain cursor, uncommitted bundles, private notes, and PIN state behind a
    /// Privacy Curtain whenever a human seat would otherwise be active.
    pub fn read_save_and_seal(
        save_path: &Path,
        seal_path: &Path,
        commodities: Option<CommodityDisplayMap>,
    ) -> Result<Self, StructuredError> {
        let host = ClubHost::read_save_and_seal(save_path, seal_path)
            .map_err(|err| scrub_engine_error(&err))?;
        let mut session = Self::from_host(host, commodities, true)?;
        session.resumed_seal_path = Some(seal_path.to_path_buf());
        Ok(session)
    }

    /// Applies CLI/env accessibility options (`NO_COLOR` / `--no-color` and `--screen-reader`)
    /// consistently across the host session and all seat/end-of-season UI state holders.
    pub(crate) fn configure_accessibility(&mut self, no_color: bool, screen_reader: bool) {
        self.no_color = no_color;
        self.screen_reader = screen_reader;
        for state in &mut self.seat_states {
            state.set_no_color(no_color);
            state.set_screen_reader(screen_reader);
        }
        if let Some(eos) = &mut self.end_of_season {
            eos.ui_state.set_no_color(no_color);
            eos.ui_state.set_screen_reader(screen_reader);
        }
    }

    pub(crate) fn configure_diplomacy(
        &mut self,
        keystore_root: Option<&Path>,
        relay_url: Option<&str>,
        ledger_proof: Option<LedgerProofView>,
    ) -> Result<(), StructuredError> {
        let root_path = keystore_root
            .map(Path::to_path_buf)
            .or_else(|| {
                self.autosave_paths
                    .as_ref()
                    .and_then(|(s, _)| s.parent().map(Path::to_path_buf))
            })
            .unwrap_or_else(|| PathBuf::from("."));

        let mut store = LocalKeyStore::open(&root_path).map_err(|e| {
            host_error(
                "KEYSTORE_ERROR",
                &scrub_tui_diagnostic_text(&e.to_string()),
                None,
            )
        })?;

        let table_id = self.host.table_id();
        let n = self.host.seat_count();
        let mut all_pubkeys = BTreeMap::new();
        for s in 0..n {
            let is_human = self.human_seats.get(usize::from(s)).copied() == Some(true);
            if is_human || relay_url.is_none() {
                let pk = store.ensure_seat_key(table_id, s).map_err(|e| {
                    host_error(
                        "KEYSTORE_ERROR",
                        &scrub_tui_diagnostic_text(&e.to_string()),
                        None,
                    )
                })?;
                all_pubkeys.insert(s, pk);
            }
        }

        if let Some(url) = relay_url {
            let client = WhisperLoopbackClient::connect_loopback(url).map_err(|e| {
                host_error(
                    "WHISPER_RELAY_URL",
                    &scrub_tui_diagnostic_text(&e.to_string()),
                    None,
                )
            })?;
            for (s, pk) in &all_pubkeys {
                client.register_seat_pubkey(*s, None, pk).map_err(|e| {
                    host_error(
                        "WHISPER_REGISTER_FAILED",
                        &scrub_tui_diagnostic_text(&e.to_string()),
                        None,
                    )
                })?;
            }
            self.whisper_client = Some(client);
            self.local_whisper_relay = None;
        } else {
            let mut seats = Vec::with_capacity(usize::from(n));
            for s in 0..n {
                let pk = all_pubkeys.get(&s).cloned().unwrap_or_default();
                seats.push(SeatSessionPubkey {
                    seat: s,
                    guild: format!("GuildSeat{s}"),
                    ed25519_pubkey_hex: pk,
                });
            }
            let cfg = WhisperTableConfig {
                table_id,
                mode: TableMode::Club,
                seat_count: n,
                seats,
            };
            let turn = self.host.turn().max(1);
            let coord = WhisperRelayCoordinator::new(cfg, turn, 1).map_err(|e| {
                host_error(
                    "WHISPER_INIT_FAILED",
                    &scrub_tui_diagnostic_text(&e.to_string()),
                    None,
                )
            })?;
            self.local_whisper_relay = Some(coord);
            self.whisper_client = None;
        }

        self.registered_pubkeys = all_pubkeys;
        self.whisper_keystore = Some(store);
        for st in &mut self.seat_states {
            st.set_ledger_proof(ledger_proof.clone());
        }
        self.poll_whisper_inbox();
        Ok(())
    }

    pub(crate) fn poll_whisper_inbox(&mut self) {
        let _ = self.poll_whisper_inbox_inner();
    }

    pub(crate) fn poll_whisper_inbox_if_due(&mut self) -> WhisperPollOutcome {
        if self.whisper_client.is_none() {
            return WhisperPollOutcome::NotDue;
        }
        let interval = remote_poll_interval(self.consecutive_whisper_poll_failures);
        if self
            .last_whisper_poll_at
            .is_some_and(|last| last.elapsed() < interval)
        {
            return WhisperPollOutcome::NotDue;
        }
        self.poll_whisper_inbox_inner()
    }

    fn poll_whisper_inbox_inner(&mut self) -> WhisperPollOutcome {
        let n = usize::from(self.host.seat_count());
        let mut first_err: Option<String> = None;
        let mut polled_remote = false;
        for s in 0..self.host.seat_count() {
            let idx = usize::from(s);
            if idx >= n {
                continue;
            }
            if self.human_seats.get(idx).copied() != Some(true) {
                continue;
            }
            if let Some(client) = &self.whisper_client {
                polled_remote = true;
                match client.fetch_inbox(s) {
                    Ok(resp) => {
                        let messages = resp
                            .messages
                            .iter()
                            .map(delivered_to_received_view)
                            .collect();
                        if let Some(prev) = &self.whisper_statuses[idx]
                            && prev.is_error
                            && prev.message.starts_with("Whisper relay unavailable")
                        {
                            self.whisper_statuses[idx] =
                                if self.consecutive_whisper_poll_failures > 0 {
                                    Some(WhisperDeskStatus {
                                        is_error: false,
                                        message: "Reconnected to whisper relay — inbox synced."
                                            .to_owned(),
                                    })
                                } else {
                                    None
                                };
                        }
                        self.seat_states[idx].set_whisper_inbox(WhisperInboxSnapshot {
                            current_sub_round: resp.sub_round,
                            pending_in_window: u16::try_from(resp.pending_in_window)
                                .unwrap_or(u16::MAX),
                            messages,
                            last_status: self.whisper_statuses[idx].clone(),
                        });
                    }
                    Err(err) => {
                        let msg = scrub_player_alert_jargon(&format!(
                            "Whisper relay unavailable (poll failed): {err}"
                        ));
                        let status = WhisperDeskStatus {
                            is_error: true,
                            message: msg.clone(),
                        };
                        if idx < self.whisper_statuses.len() {
                            self.whisper_statuses[idx] = Some(status.clone());
                        }
                        if self.whisper_events.last().map(String::as_str) != Some(msg.as_str()) {
                            self.whisper_events.push(msg.clone());
                        }
                        self.seat_states[idx].set_whisper_status(Some(status));
                        if first_err.is_none() {
                            first_err = Some(msg);
                        }
                    }
                }
            } else if let Some(coord) = &self.local_whisper_relay {
                let (_, sub_round) = coord.active_window();
                let messages = self
                    .local_delivered_whispers
                    .get(&s)
                    .map(|msgs| msgs.iter().map(delivered_to_received_view).collect())
                    .unwrap_or_default();
                self.seat_states[idx].set_whisper_inbox(WhisperInboxSnapshot {
                    current_sub_round: sub_round,
                    pending_in_window: u16::try_from(coord.pending_count()).unwrap_or(u16::MAX),
                    messages,
                    last_status: self.whisper_statuses[idx].clone(),
                });
            }
        }
        if !polled_remote {
            return WhisperPollOutcome::NotDue;
        }
        let poll_now = std::time::Instant::now();
        self.last_whisper_poll_at = Some(poll_now);
        if let Some(err) = first_err {
            self.consecutive_whisper_poll_failures =
                self.consecutive_whisper_poll_failures.saturating_add(1);
            self.last_whisper_poll_error = Some(err.clone());
            self.whisper_poll_recovered_until = None;
            return WhisperPollOutcome::Failed {
                err,
                consecutive_failures: self.consecutive_whisper_poll_failures,
            };
        }
        self.last_whisper_poll_ok_at = Some(poll_now);
        self.last_whisper_poll_error = None;
        let recovered_from_failures = self.consecutive_whisper_poll_failures;
        self.consecutive_whisper_poll_failures = 0;
        if recovered_from_failures > 0 {
            self.whisper_poll_recovered_until = Some(poll_now + Duration::from_secs(6));
        }
        WhisperPollOutcome::UpToDate {
            recovered_from_failures,
        }
    }

    fn sync_whisper_status_only(&mut self, seat: Seat, is_error: bool, message: String) {
        let idx = usize::from(seat.0);
        let status = WhisperDeskStatus {
            is_error,
            message: scrub_player_alert_jargon(&message),
        };
        if idx < self.whisper_statuses.len() {
            self.whisper_statuses[idx] = Some(status.clone());
        }
        if let Some(client) = &self.whisper_client {
            if let Ok(resp) = client.fetch_inbox(seat.0) {
                let messages = resp
                    .messages
                    .iter()
                    .map(delivered_to_received_view)
                    .collect();
                self.seat_states[idx].set_whisper_inbox(WhisperInboxSnapshot {
                    current_sub_round: resp.sub_round,
                    pending_in_window: u16::try_from(resp.pending_in_window).unwrap_or(u16::MAX),
                    messages,
                    last_status: Some(status),
                });
            } else {
                self.seat_states[idx].set_whisper_status(Some(status));
            }
            return;
        }
        let messages = self
            .local_delivered_whispers
            .get(&seat.0)
            .map(|msgs| msgs.iter().map(delivered_to_received_view).collect())
            .unwrap_or_default();
        let (sub_round, pending) = self
            .local_whisper_relay
            .as_ref()
            .map_or((1, 0), |c| (c.active_window().1, c.pending_count()));
        self.seat_states[idx].set_whisper_inbox(WhisperInboxSnapshot {
            current_sub_round: sub_round,
            pending_in_window: u16::try_from(pending).unwrap_or(u16::MAX),
            messages,
            last_status: Some(status),
        });
    }

    /// Expands the `"Previously This Season"` resume digest for human seats when resuming a
    /// season that already has swept [`PublicSweepReceipt`] turns.
    pub(crate) fn activate_resume_digest_if_swept(&mut self) {
        if self.host.public_receipts().is_empty() {
            return;
        }
        for (idx, is_human) in self.human_seats.iter().copied().enumerate() {
            if is_human {
                if let Some(pending) = self.pending_resume_digest.get_mut(idx) {
                    *pending = true;
                }
                if let Some(state) = self.seat_states.get_mut(idx) {
                    state.set_resume_digest_open(true);
                }
            }
        }
    }

    /// Opens the Privacy Curtain for the currently active human seat using `open_curtain_for_seat`.
    pub(crate) fn open_initial_curtain_for_active_human(&mut self) {
        if self.curtain.is_none()
            && let Some(active) = self.active_human_seat()
        {
            self.open_curtain_for_seat(active);
        }
    }

    /// Returns `true` when post-season finalization succeeded while replay export or `.seal` cleanup
    /// failed (signaling exit code `3` partial success in CLI).
    #[must_use]
    pub fn has_partial_post_season_failure(&self) -> bool {
        self.host.phase() == TurnPhase::Completed
            && self
                .end_of_season
                .as_ref()
                .is_some_and(|eos| eos.active_export_error().is_some())
    }

    fn resolve_replay_and_seal_paths(&self) -> (PathBuf, PathBuf) {
        let tid = self.host.table_id().0;
        let default_name = format!("club-{tid}.replay.json");
        if let Some((save_path, seal_path)) = &self.autosave_paths {
            let parent = save_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            return (parent.join(default_name), seal_path.clone());
        }
        (
            PathBuf::from(default_name),
            PathBuf::from(format!("club-{tid}.seal")),
        )
    }

    /// Wipes the private `.seal` sidecar cleanly once the season finishes and replay log is
    /// exported, refusing wedged or in-progress sessions.
    pub(crate) fn wipe_seal_after_season_export(
        &self,
        seal_path: &Path,
    ) -> Result<(), StructuredError> {
        if self.is_wedged() {
            return Err(host_error(
                "SESSION_WEDGED",
                "refused wiping .seal for a wedged Club session",
                Some("Resolve or resume from a clean autosave before wiping .seal."),
            ));
        }
        if self.host.phase() != TurnPhase::Completed {
            return Err(host_error(
                "SEASON_NOT_FINISHED",
                "refused wiping .seal before season reaches Completed phase",
                None,
            ));
        }
        ClubHost::wipe_seal_file(seal_path).map_err(|err| scrub_engine_error(&err))
    }

    /// Wipes a finished `.seal` sidecar cleanly.
    #[cfg(test)]
    pub fn wipe_seal_file(seal_path: &Path) -> Result<(), EngineError> {
        ClubHost::wipe_seal_file(seal_path)
    }

    /// Returns this table's [`TableId`].
    #[must_use]
    pub const fn table_id(&self) -> TableId {
        self.host.table_id()
    }

    /// Returns the deterministic pretty JSON bytes of this finished season's `SeasonReplayLog`
    /// when in [`TurnPhase::Completed`] (`None` otherwise), so `--resume A/... --save-dir B`
    /// retries can recognize a byte-identical replay already written into `B`.
    #[must_use]
    pub(crate) fn expected_completed_replay_bytes(&self) -> Option<Vec<u8>> {
        if self.host.phase() != TurnPhase::Completed {
            return None;
        }
        self.end_of_season
            .as_ref()?
            .replay_log
            .to_json_pretty_bytes()
            .ok()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn public_spec(&self) -> league_core::PublicTableSpec {
        self.host.public_spec()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn pins_enabled(&self) -> bool {
        self.pins_enabled
    }

    /// Records a scrubbed host-level error banner for the currently active seat.
    #[cfg(test)]
    pub fn record_scrubbed_host_error(&mut self, code: &'static str, raw_msg: &str) {
        if let Some(active) = self.active_human_seat() {
            self.last_errors[usize::from(active.0)] = Some(host_error(code, raw_msg, None));
        }
    }

    /// Builds the plain owned [`SeatScreenView`] for either the Curtain hand-off, the active
    /// seat's [`SeatObservation`], post-season reveal/summary screens, or a strictly public
    /// standby view when no human seat is active.
    pub fn build_current_view(
        &self,
        viewport: ViewportSize,
    ) -> Result<SeatScreenView, EngineError> {
        if let Some(curtain) = &self.curtain {
            return Ok(league_seat_ui::apply_accessibility(
                league_seat_ui::curtain_view(
                    self.host.table_id(),
                    Turn(self.host.turn()),
                    self.pass,
                    curtain.next_seat,
                    viewport,
                    curtain.space_armed,
                    Self::curtain_pin_prompt(curtain),
                ),
                self.no_color,
                self.screen_reader,
            ));
        }
        let Some(target_seat) = self.active_human_seat() else {
            if !self.quit_requested && !self.is_wedged() {
                if self.host.phase() == TurnPhase::AwaitingMandateReveal {
                    let mut view = league_seat_ui::render_awaiting_reveal_screen(
                        self.host.table_id(),
                        Turn(self.host.turn()),
                        AwaitingRevealProgress {
                            revealed_count: ClubSessionCheckpoint::revealed_mandate_count(
                                &self.host,
                            ),
                            seat_count: self.host.seat_count(),
                        },
                        viewport,
                    );
                    if let Some(err) = &self.post_season_error
                        && let Some(status) = &mut view.status_line
                    {
                        let banner = scrub_secret_text(&format!(
                            "▼ REFUSED [{}]: {}",
                            err.code, err.message
                        ));
                        status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                            banner,
                            ViewStyle::plain().with_fg(ViewColor::Red).bold(),
                        )]));
                    }
                    return Ok(league_seat_ui::apply_accessibility(
                        view,
                        self.no_color,
                        self.screen_reader,
                    ));
                }
                if self.host.phase() == TurnPhase::Completed
                    && let Some(eos) = &self.end_of_season
                {
                    let mut view = league_seat_ui::render_end_of_season_screen(
                        &eos.data,
                        &eos.ui_state,
                        self.commodities.as_ref(),
                        viewport,
                    );
                    if eos.ui_state.active_tab() == EndOfSeasonTab::ReplayExport
                        && let Some(panel) = view.zones.first_mut().map(|z| &mut z.panel)
                    {
                        let (replay_path, _) = self.resolve_replay_and_seal_paths();
                        push_wrapped_plain_rows(
                            &mut panel.rows,
                            "Replay path",
                            &scrub_secret_text(&replay_path.display().to_string()),
                            74,
                        );
                        if let Some(err) = &eos.export_error {
                            push_wrapped_export_error_rows(&mut panel.rows, "Export error", err);
                        }
                        if let Some(tx_err) = &eos.transcript_export_error {
                            push_wrapped_export_error_rows(
                                &mut panel.rows,
                                "Transcript error",
                                tx_err,
                            );
                        }
                        sync_panel_scroll_total(panel);
                    }
                    if let Some(err) = eos.active_export_error()
                        && let Some(status) = &mut view.status_line
                    {
                        let banner = scrub_player_alert_jargon(&format!(
                            "▼ REFUSED [{}]: {}",
                            err.code, err.message
                        ));
                        status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                            banner,
                            ViewStyle::plain().with_fg(ViewColor::Red).bold(),
                        )]));
                    }
                    return Ok(league_seat_ui::apply_accessibility(
                        view,
                        self.no_color || self.screen_reader,
                        false,
                    ));
                }
            }
            let mut view = league_seat_ui::neutral_session_view(
                self.host.table_id(),
                Turn(self.host.turn()),
                self.host.phase(),
                self.pass,
                self.quit_requested,
                self.is_wedged(),
                viewport,
            );
            if let Some((save_path, save_err)) = &self.autosave_halted_info
                && let Some(panel) = view.zones.first_mut().map(|z| &mut z.panel)
            {
                let mut rows = Vec::new();
                if let Some(header_row) = panel.rows.first().cloned() {
                    rows.push(header_row);
                }
                rows.push(ViewRow::from_plain(format!(
                    "Autosave failed [{}] — session halted; press q to quit.",
                    save_err.code
                )));
                push_wrapped_plain_rows(
                    &mut rows,
                    "Save path",
                    &scrub_secret_text(&save_path.display().to_string()),
                    74,
                );
                push_wrapped_plain_rows(
                    &mut rows,
                    "Reason",
                    &scrub_secret_text(&save_err.message),
                    74,
                );
                panel.rows = rows;
            }
            if let Some(err) = &self.advance_halted_error
                && let Some(status) = &mut view.status_line
            {
                let banner = scrub_player_alert_jargon(&format!(
                    "▼ REFUSED [{}]: {}",
                    err.code, err.message
                ));
                status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    banner,
                    ViewStyle::plain().with_fg(ViewColor::Red).bold(),
                )]));
            }
            return Ok(league_seat_ui::apply_accessibility(
                view,
                self.no_color,
                self.screen_reader,
            ));
        };
        let obs = self.observe_seat_checked(target_seat)?;
        let idx = usize::from(target_seat.0);
        let mut view = league_seat_ui::render_turn_screen(
            &obs,
            &self.seat_states[idx],
            self.pass,
            self.commodities.as_ref(),
            viewport,
        );
        if let Some(err) = &self.last_errors[idx]
            && let Some(status) = &mut view.status_line
        {
            let banner =
                scrub_player_alert_jargon(&format!("▼ REFUSED [{}]: {}", err.code, err.message));
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                banner,
                ViewStyle::plain().with_fg(ViewColor::Red).bold(),
            )]));
        } else if self.consecutive_whisper_poll_failures > 0
            && let Some(status) = &mut view.status_line
        {
            let retry_lbl =
                format_retry_interval(remote_poll_interval(self.consecutive_whisper_poll_failures));
            let stale_suffix = self
                .last_whisper_poll_ok_at
                .map(|t| format!("; last sync {}s ago", t.elapsed().as_secs()))
                .unwrap_or_default();
            let err_detail = self
                .last_whisper_poll_error
                .as_deref()
                .unwrap_or("poll failed");
            let banner = scrub_player_alert_jargon(&format!(
                "▼ WHISPER RELAY STALLED — retrying in {retry_lbl}{stale_suffix}: {err_detail}"
            ));
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                banner,
                ViewStyle::plain().with_fg(ViewColor::Yellow).bold(),
            )]));
        } else if self
            .whisper_poll_recovered_until
            .is_some_and(|until| std::time::Instant::now() < until)
            && let Some(status) = &mut view.status_line
        {
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                "▲ Reconnected — whisper relay inbox synced".to_owned(),
                ViewStyle::plain().with_fg(ViewColor::Green).bold(),
            )]));
        }
        Ok(league_seat_ui::apply_accessibility(
            view,
            self.no_color || self.screen_reader,
            false,
        ))
    }

    /// Renders the active view (Curtain, neutral standby, or active seat's turn screen) onto `frame`.
    pub fn render_current_frame(&self, frame: &mut Frame<'_>) -> Result<(), EngineError> {
        let viewport = ViewportSize::new(frame.area().width, frame.area().height);
        let view = self.build_current_view(viewport)?;
        draw_screen_view(frame, &view);
        Ok(())
    }

    /// Routes one [`SeatKeyEvent`] through either Curtain confirmation or `league-seat-ui` and
    /// applies any emitted [`SeatIntent`] after host validation.
    pub fn handle_key_event(
        &mut self,
        key: SeatKeyEvent,
        viewport: ViewportSize,
    ) -> Result<(), StructuredError> {
        if self.is_wedged() {
            self.curtain_dead_until = None;
        } else if let Some(until) = self.curtain_dead_until {
            if self.now < until {
                return Ok(());
            }
            self.curtain_dead_until = None;
        }

        if let Some(curtain) = &mut self.curtain {
            if key.is_repeat {
                return Ok(());
            }
            let next = curtain.next_seat;
            let next_idx = usize::from(next.0);
            if let Some(entry) = &mut curtain.pin_entry {
                match key.code {
                    SeatKeyCode::Char('c') if key.modifiers.ctrl => {
                        self.quit_requested = true;
                    }
                    SeatKeyCode::Esc => {
                        curtain.pin_entry = None;
                        curtain.space_armed = false;
                        curtain.locked_out_reset = false;
                    }
                    SeatKeyCode::Backspace => {
                        entry.digits.pop();
                    }
                    SeatKeyCode::Char(ch)
                        if ch.is_ascii_digit()
                            && !key.modifiers.ctrl
                            && !key.modifiers.alt
                            && entry.digits.len() < 4 =>
                    {
                        entry.digits.push(ch);
                    }
                    SeatKeyCode::Enter if entry.digits.len() == 4 => {
                        let pin_matches_or_set = match entry.mode {
                            CurtainPinMode::SetInitialPin => {
                                self.seat_pins[next_idx] = Some(entry.digits.clone());
                                true
                            }
                            CurtainPinMode::VerifyPin => {
                                self.seat_pins[next_idx].as_deref() == Some(entry.digits.as_str())
                            }
                            CurtainPinMode::Inactive => true,
                        };
                        if pin_matches_or_set {
                            let need_autosave = entry.mode == CurtainPinMode::SetInitialPin;
                            self.curtain = None;
                            self.active_pass_started_at =
                                Some(self.now.saturating_add(CURTAIN_LIFT_DEAD_TIME));
                            self.curtain_dead_until =
                                Some(self.now.saturating_add(CURTAIN_LIFT_DEAD_TIME));
                            self.pending_input_drain = true;
                            self.pending_screen_clear = true;
                            self.restore_seat_ui_from_host(next);
                            if need_autosave {
                                self.maybe_autosave()?;
                            }
                        } else {
                            entry.digits.clear();
                            entry.wrong_tries = entry.wrong_tries.saturating_add(1);
                            if entry.wrong_tries >= 3 {
                                curtain.pin_entry = None;
                                curtain.space_armed = false;
                                curtain.locked_out_reset = true;
                            }
                        }
                    }
                    _ => {}
                }
                return Ok(());
            }

            match key.code {
                SeatKeyCode::Char('c') if key.modifiers.ctrl => {
                    self.quit_requested = true;
                }
                SeatKeyCode::Char('q') | SeatKeyCode::Esc => {
                    self.quit_requested = true;
                }
                SeatKeyCode::Char(' ') => {
                    curtain.space_armed = true;
                    curtain.locked_out_reset = false;
                }
                SeatKeyCode::Enter if curtain.space_armed => {
                    if self.pins_enabled {
                        let mode = if self.seat_pins[next_idx].is_some() {
                            CurtainPinMode::VerifyPin
                        } else {
                            CurtainPinMode::SetInitialPin
                        };
                        curtain.locked_out_reset = false;
                        curtain.pin_entry = Some(CurtainPinEntry {
                            mode,
                            digits: String::new(),
                            wrong_tries: 0,
                        });
                    } else {
                        self.curtain = None;
                        self.active_pass_started_at =
                            Some(self.now.saturating_add(CURTAIN_LIFT_DEAD_TIME));
                        self.curtain_dead_until =
                            Some(self.now.saturating_add(CURTAIN_LIFT_DEAD_TIME));
                        self.pending_input_drain = true;
                        self.pending_screen_clear = true;
                        self.restore_seat_ui_from_host(next);
                    }
                }
                _ => {
                    curtain.space_armed = false;
                }
            }
            return Ok(());
        }

        let Some(active) = self.active_human_seat() else {
            if key.is_repeat
                && !(self.host.phase() == TurnPhase::Completed
                    && !self.is_wedged()
                    && !self.quit_requested)
            {
                return Ok(());
            }
            if !self.is_wedged() && !self.quit_requested {
                if self.host.phase() == TurnPhase::AwaitingMandateReveal {
                    self.post_season_error = None;
                    if let Some(intent) = league_seat_ui::handle_awaiting_reveal_key(key)
                        && let Err(err) = self.apply_post_season_intent(intent)
                    {
                        self.post_season_error = Some(err.clone());
                        return Err(err);
                    }
                    return Ok(());
                }
                if self.host.phase() == TurnPhase::Completed
                    && let Some((data, ui_state)) = self
                        .end_of_season
                        .as_ref()
                        .map(|eos| (eos.data.clone(), eos.ui_state.clone()))
                {
                    let step = league_seat_ui::handle_end_of_season_key(
                        &data,
                        ui_state,
                        self.commodities.as_ref(),
                        viewport,
                        key,
                    );
                    if let Some(eos) = &mut self.end_of_season {
                        eos.ui_state = step.state;
                    }
                    if let Some(intent) = step.intent {
                        self.apply_post_season_intent(intent)?;
                    }
                    return Ok(());
                }
            }
            if !key.is_repeat
                && (matches!(key.code, SeatKeyCode::Char('q') | SeatKeyCode::Esc)
                    || (key.code == SeatKeyCode::Char('c') && key.modifiers.ctrl))
            {
                self.quit_requested = true;
            }
            return Ok(());
        };

        let idx = usize::from(active.0);
        self.last_errors[idx] = None;
        let obs = self
            .observe_seat_checked(active)
            .map_err(|err| scrub_engine_error(&err))?;
        let state = self.seat_states[idx].clone();
        let step = league_seat_ui::handle_seat_key(
            &obs,
            state,
            self.pass,
            self.commodities.as_ref(),
            viewport,
            key,
        );
        drop(obs);
        self.seat_states[idx] = step.state;
        self.seat_notes[idx] = self.seat_states[idx].notes_draft().to_owned();
        if let Some(intent) = step.intent
            && let Err(err) = self.apply_seat_intent(active, intent)
        {
            self.last_errors[idx] = Some(err.clone());
            return Err(err);
        }
        Ok(())
    }

    fn compute_raw_what_if(
        &mut self,
        obs: &SeatObservation,
        req: &league_core::HumanWhatIfRequest,
    ) -> Result<WhatIfPreview, StructuredError> {
        #[cfg(test)]
        if let Some(injected) = self.injected_raw_what_if.take() {
            return Ok(injected);
        }
        preview_what_if(&obs.to_public_preview_state(), req).map_err(|err| scrub_engine_error(&err))
    }

    /// Validates and applies a plain owned [`SeatIntent`] strictly if `submitting_seat` is the
    /// active keyboard seat and all payload seat indices and engine checks succeed.
    ///
    /// Any refusal returns a scrubbed [`StructuredError`] with a named error code and **mutates
    /// zero engine or UI state**.
    pub fn apply_seat_intent(
        &mut self,
        submitting_seat: Seat,
        intent: SeatIntent,
    ) -> Result<(), StructuredError> {
        let Some(active) = self.active_human_seat() else {
            return Err(host_error(
                "INACTIVE_SEAT_INTENT",
                &format!(
                    "refused {:?} for seat {}: no active human keyboard turn",
                    intent.kind, submitting_seat.0
                ),
                Some("Wait until Curtain hand-off finishes for that seat."),
            ));
        };
        if active != submitting_seat {
            return Err(host_error(
                "INACTIVE_SEAT_INTENT",
                &format!(
                    "refused {:?} for seat {} while seat {} is active",
                    intent.kind, submitting_seat.0, active.0
                ),
                Some("Submit actions only for the currently active seat."),
            ));
        }

        let unexpected_payload = match intent.kind {
            SeatIntentKind::SubmitMarketAction => {
                intent.bundle_action.is_some()
                    || intent.what_if.is_some()
                    || intent.whisper.is_some()
            }
            SeatIntentKind::UpdateBundle => {
                intent.market_action.is_some()
                    || intent.what_if.is_some()
                    || intent.whisper.is_some()
            }
            SeatIntentKind::RequestWhatIf => {
                intent.market_action.is_some()
                    || intent.bundle_action.is_some()
                    || intent.whisper.is_some()
            }
            SeatIntentKind::SendWhisper => {
                intent.market_action.is_some()
                    || intent.bundle_action.is_some()
                    || intent.what_if.is_some()
            }
            SeatIntentKind::LockAndHandOff
            | SeatIntentKind::OpenChronicleModal
            | SeatIntentKind::CloseChronicleModal
            | SeatIntentKind::ReleaseWhisperTick
            | SeatIntentKind::OpenLedgerDrawer
            | SeatIntentKind::CloseLedgerDrawer
            | SeatIntentKind::OpenHelpModal
            | SeatIntentKind::CloseHelpModal
            | SeatIntentKind::SubmitMandateReveal
            | SeatIntentKind::ExportReplay
            | SeatIntentKind::ExportTranscript
            | SeatIntentKind::Quit => {
                intent.market_action.is_some()
                    || intent.bundle_action.is_some()
                    || intent.what_if.is_some()
                    || intent.whisper.is_some()
            }
        };
        if unexpected_payload {
            return Err(host_error(
                "UNEXPECTED_INTENT_PAYLOAD",
                &format!(
                    "refused {:?}: extra payload fields not matching intent kind",
                    intent.kind
                ),
                Some("Populate only the payload field named by SeatIntentKind."),
            ));
        }

        let idx = usize::from(submitting_seat.0);
        match intent.kind {
            SeatIntentKind::SubmitMarketAction => {
                let action = intent.market_action.ok_or_else(|| {
                    host_error(
                        "MISSING_MARKET_ACTION",
                        "missing market_action payload",
                        None,
                    )
                })?;
                if action.actor_seat() != submitting_seat.0 {
                    return Err(host_error(
                        "SEAT_MISMATCH",
                        &format!(
                            "refused MarketAction targeting actor seat {} while seat {} is active",
                            action.actor_seat(),
                            submitting_seat.0
                        ),
                        None,
                    ));
                }
                if matches!(action, MarketAction::CancelOffer { .. }) && self.host.cancel_locked() {
                    return Err(host_error(
                        "CANCEL_LOCKED",
                        "CancelOffer is blocked after Phase-1 cancel lock engaged",
                        None,
                    ));
                }
                self.host
                    .apply_market_action(action)
                    .map_err(|err| scrub_engine_error(&err))?;
                Ok(())
            }
            SeatIntentKind::UpdateBundle => {
                let op = intent.bundle_action.ok_or_else(|| {
                    host_error(
                        "MISSING_BUNDLE_ACTION",
                        "missing bundle_action payload",
                        None,
                    )
                })?;
                let mut candidate = self.pending_bundles[idx].clone();
                op.apply_to(&mut candidate);
                let turn = self.host.turn();
                if candidate.council_vote.is_some() && !turn.is_multiple_of(4) {
                    return Err(host_error(
                        "INVALID_VOTE_TURN",
                        &format!(
                            "council_vote is allowed only on turns divisible by 4 (turn {turn})"
                        ),
                        None,
                    ));
                }
                if !candidate.charter_bids.is_empty() && !turn.is_multiple_of(6) {
                    return Err(host_error(
                        "INVALID_CHARTER_TURN",
                        &format!(
                            "charter_bids are allowed only on turns divisible by 6 (turn {turn})"
                        ),
                        None,
                    ));
                }
                let obs = self
                    .observe_seat_checked(submitting_seat)
                    .map_err(|err| scrub_engine_error(&err))?;
                let _preview = preview_seat_bundle(
                    &obs.to_public_preview_state(),
                    &AiPreviewRequest {
                        seat: submitting_seat.0,
                        market_actions: Vec::new(),
                        bundle: candidate.clone(),
                    },
                )
                .map_err(|err| scrub_engine_error(&err))?;
                self.pending_bundles[idx] = candidate.clone();
                self.seat_states[idx].set_staged_bundle(candidate);
                Ok(())
            }
            SeatIntentKind::RequestWhatIf => {
                let req = intent.what_if.ok_or_else(|| {
                    host_error(
                        "MISSING_WHAT_IF_REQUEST",
                        "missing what_if request payload",
                        None,
                    )
                })?;
                if req.seat != submitting_seat.0 {
                    return Err(host_error(
                        "SEAT_MISMATCH",
                        &format!(
                            "refused What-If request for seat {} while seat {} is active",
                            req.seat, submitting_seat.0
                        ),
                        None,
                    ));
                }
                let obs = self
                    .observe_seat_checked(submitting_seat)
                    .map_err(|err| scrub_engine_error(&err))?;
                let mut preview = self.compute_raw_what_if(&obs, &req)?;
                for refused in &mut preview.refused_market_actions {
                    refused.message = scrub_secret_text(&refused.message);
                }
                self.seat_states[idx].set_what_if_preview(Some(preview));
                Ok(())
            }
            SeatIntentKind::OpenChronicleModal => {
                self.seat_states[idx].set_chronicle_open(true);
                Ok(())
            }
            SeatIntentKind::CloseChronicleModal => {
                self.seat_states[idx].set_chronicle_open(false);
                Ok(())
            }
            SeatIntentKind::OpenLedgerDrawer => {
                self.seat_states[idx].set_ledger_drawer_open(true);
                Ok(())
            }
            SeatIntentKind::CloseLedgerDrawer => {
                self.seat_states[idx].set_ledger_drawer_open(false);
                Ok(())
            }
            SeatIntentKind::OpenHelpModal => {
                self.seat_states[idx].set_help_open(true);
                Ok(())
            }
            SeatIntentKind::CloseHelpModal => {
                self.seat_states[idx].set_help_open(false);
                Ok(())
            }
            SeatIntentKind::SendWhisper => {
                let Some(payload) = intent.whisper else {
                    return Err(host_error(
                        "MISSING_WHISPER_PAYLOAD",
                        "missing whisper payload",
                        None,
                    ));
                };
                if let Err(err) = payload.header.validate(self.host.seat_count()) {
                    let msg = scrub_player_alert_jargon(&format!("Invalid whisper header: {err}"));
                    self.sync_whisper_status_only(submitting_seat, true, msg);
                    return Ok(());
                }
                // Pre-send validation uses Step 6a's single word/char cap BEFORE signing or sending.
                let word_count = match check_whisper_word_limit(&payload.header, &payload.body) {
                    Ok(w) => w,
                    Err(refusal) => {
                        self.whisper_events
                            .push(format!("refused_pre_send: {refusal}"));
                        self.sync_whisper_status_only(submitting_seat, true, refusal);
                        return Ok(());
                    }
                };

                if self.whisper_keystore.is_none()
                    || (self.whisper_client.is_none() && self.local_whisper_relay.is_none())
                {
                    self.configure_diplomacy(None, None, None)?;
                }

                let (turn, sub_round) = if let Some(client) = &self.whisper_client {
                    let inbox = client.fetch_inbox(submitting_seat.0).map_err(|e| {
                        host_error(
                            "WHISPER_RELAY_IO",
                            &scrub_player_alert_jargon(&e.to_string()),
                            None,
                        )
                    })?;
                    (inbox.turn, inbox.sub_round)
                } else if let Some(coord) = &self.local_whisper_relay {
                    coord.active_window()
                } else {
                    (self.host.turn().max(1), 1)
                };

                let pair = (submitting_seat.0, payload.recipient_seat);
                let seq = self
                    .whisper_next_seq
                    .get(&pair)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                let unsigned = UnsignedWhisperEnvelope {
                    table_id: self.host.table_id(),
                    turn,
                    sub_round,
                    sender_seat: submitting_seat.0,
                    recipient_seat: payload.recipient_seat,
                    envelope_seq: seq,
                    header: payload.header,
                    untrusted_body: payload.body,
                };
                let Some(keystore) = self.whisper_keystore.as_mut() else {
                    return Err(host_error(
                        "KEYSTORE_UNAVAILABLE",
                        "local keystore unavailable",
                        None,
                    ));
                };
                let signed = keystore.sign_whisper(&unsigned).map_err(|e| {
                    host_error(
                        "WHISPER_SIGN_FAILED",
                        &scrub_tui_diagnostic_text(&e.to_string()),
                        None,
                    )
                })?;

                let dispatch_res = if let Some(client) = &self.whisper_client {
                    client.submit_envelope(&signed).map_err(|e| e.to_string())
                } else if let Some(coord) = &mut self.local_whisper_relay {
                    coord.ingest_signed_envelope(&signed).map_err(|d| {
                        format!("whisper dropped by local coordinator: {:?}", d.reason)
                    })
                } else {
                    Err("no whisper relay configured".to_owned())
                };

                match dispatch_res {
                    Ok(()) => {
                        self.whisper_next_seq.insert(pair, seq);
                        self.seat_states[idx].clear_whisper_draft();
                        let notice = format!(
                            "Sent signed whisper #{seq} ({word_count} words) to S{} in sub-round S{sub_round}.",
                            payload.recipient_seat
                        );
                        self.whisper_events.push(notice.clone());
                        self.sync_whisper_status_only(submitting_seat, false, notice);
                        Ok(())
                    }
                    Err(err_msg) => {
                        self.whisper_events.push(format!(
                            "relay_rejected: {}",
                            scrub_player_alert_jargon(&err_msg)
                        ));
                        self.sync_whisper_status_only(submitting_seat, true, err_msg);
                        Ok(())
                    }
                }
            }
            SeatIntentKind::ReleaseWhisperTick => {
                if self.whisper_client.is_none() && self.local_whisper_relay.is_none() {
                    self.configure_diplomacy(None, None, None)?;
                }
                if let Some(client) = &self.whisper_client {
                    match client.release_tick() {
                        Ok(rel) => {
                            let notice = format!(
                                "Released whisper sub-round S{}: {} delivered, {} dropped.",
                                rel.sub_round, rel.accepted_count, rel.dropped_count
                            );
                            self.whisper_events.push(notice.clone());
                            self.sync_whisper_status_only(submitting_seat, false, notice);
                        }
                        Err(e) => {
                            self.sync_whisper_status_only(submitting_seat, true, e.to_string());
                        }
                    }
                } else if let Some(coord) = &mut self.local_whisper_relay {
                    let (cur_turn, cur_sub) = coord.active_window();
                    let Some(next_sub) = cur_sub.checked_add(1) else {
                        let msg = format!(
                            "Whisper sub-round limit reached (S{cur_sub}) for turn T{cur_turn}; lock turn to advance."
                        );
                        self.sync_whisper_status_only(submitting_seat, true, msg);
                        return Ok(());
                    };
                    match coord.release_sub_round() {
                        Ok(rel) => {
                            for batch in &rel.batches {
                                if !batch.messages.is_empty() {
                                    self.local_delivered_whispers
                                        .entry(batch.recipient_seat)
                                        .or_default()
                                        .extend(batch.messages.iter().cloned());
                                }
                            }
                            if let Err(err) = coord.advance_window(rel.turn, next_sub) {
                                self.sync_whisper_status_only(
                                    submitting_seat,
                                    true,
                                    format!(
                                        "Released whisper sub-round S{} ({} delivered), but failed opening S{next_sub}: {err}",
                                        rel.sub_round, rel.accepted_count
                                    ),
                                );
                                return Ok(());
                            }
                            let notice = format!(
                                "Released whisper sub-round S{}: {} delivered, {} dropped.",
                                rel.sub_round, rel.accepted_count, rel.dropped_count
                            );
                            self.whisper_events.push(notice.clone());
                            self.sync_whisper_status_only(submitting_seat, false, notice);
                        }
                        Err(e) => {
                            self.sync_whisper_status_only(submitting_seat, true, e.to_string());
                        }
                    }
                }
                Ok(())
            }
            SeatIntentKind::Quit => {
                self.quit_requested = true;
                Ok(())
            }
            SeatIntentKind::SubmitMandateReveal
            | SeatIntentKind::ExportReplay
            | SeatIntentKind::ExportTranscript => Err(host_error(
                "INVALID_PHASE",
                &format!(
                    "refused {:?}: only valid after season closes in AwaitingMandateReveal or Completed",
                    intent.kind
                ),
                Some("Wait until the season closes to reveal mandates or export the replay."),
            )),
            SeatIntentKind::LockAndHandOff => {
                self.seat_notes[idx] = self.seat_states[idx].notes_draft().to_owned();
                if self.pass == PassKind::SubPassB {
                    self.sub_pass_b_committed[idx] = true;
                }
                self.seat_states[idx].clear_for_hand_off();
                self.last_errors[idx] = None;
                self.active_pass_started_at = None;
                self.pending_screen_clear = true;
                self.pass_offset += 1;
                if let Err(err) = self.advance_after_human_lock() {
                    self.record_halt_error(err.clone());
                    return Err(err);
                }
                Ok(())
            }
        }
    }

    /// Validates and applies a post-season [`SeatIntent`] (`SubmitMandateReveal`, `ExportReplay`, or
    /// `Quit`) strictly outside `TalkAndMarket`.
    pub fn apply_post_season_intent(&mut self, intent: SeatIntent) -> Result<(), StructuredError> {
        let unexpected_payload = intent.market_action.is_some()
            || intent.bundle_action.is_some()
            || intent.what_if.is_some()
            || intent.whisper.is_some();
        if unexpected_payload {
            return Err(host_error(
                "UNEXPECTED_INTENT_PAYLOAD",
                &format!(
                    "refused {:?}: extra payload fields not matching intent kind",
                    intent.kind
                ),
                Some("Populate only the payload field named by SeatIntentKind."),
            ));
        }
        match intent.kind {
            SeatIntentKind::Quit => {
                self.quit_requested = true;
                Ok(())
            }
            SeatIntentKind::SubmitMandateReveal => {
                if self.host.phase() != TurnPhase::AwaitingMandateReveal {
                    return Err(host_error(
                        "INVALID_PHASE",
                        "refused SubmitMandateReveal outside AwaitingMandateReveal",
                        None,
                    ));
                }
                let revealed = ClubSessionCheckpoint::submit_next_mandate_reveal(&mut self.host)
                    .map_err(|err| scrub_engine_error(&err))?;
                if revealed == self.host.seat_count() {
                    let (scoreboard, replay_log, section, season_metrics) = self
                        .host
                        .finalize_club_season()
                        .map_err(|err| scrub_engine_error(&err))?;
                    let revealed_mandates = extract_revealed_mandates(
                        &replay_log,
                        usize::from(self.host.seat_count()),
                    )?;
                    let eos_data = build_end_of_season_data_with_provenance(
                        self.host.table_id(),
                        scoreboard,
                        revealed_mandates,
                        section.at_close,
                        season_metrics,
                        self.host.public_receipts().to_vec(),
                        section.turns,
                    );
                    let mut eos_ui_state = EndOfSeasonUiState::new();
                    eos_ui_state.set_no_color(self.no_color);
                    eos_ui_state.set_screen_reader(self.screen_reader);
                    self.end_of_season = Some(EndOfSeasonSessionState {
                        data: eos_data,
                        ui_state: eos_ui_state,
                        replay_log,
                        export_error: None,
                        transcript_export_error: None,
                    });
                    self.maybe_autosave()?;
                }
                Ok(())
            }
            SeatIntentKind::ExportReplay => {
                if self.host.phase() != TurnPhase::Completed {
                    return Err(host_error(
                        "INVALID_PHASE",
                        "refused ExportReplay outside Completed phase",
                        Some("Reveal all mandates to finalize the season before exporting."),
                    ));
                }
                let (replay_path, seal_path) = self.resolve_replay_and_seal_paths();
                let bytes = match self
                    .end_of_season
                    .as_ref()
                    .ok_or_else(|| {
                        host_error(
                            "MISSING_END_OF_SEASON_DATA",
                            "End-of-Season replay log unavailable",
                            None,
                        )
                    })
                    .and_then(|eos| {
                        eos.replay_log
                            .to_json_pretty_bytes()
                            .map_err(|err| scrub_engine_error(&err))
                    }) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if let Some(eos) = &mut self.end_of_season {
                            eos.data.export_state = ReplayExportState::Failed;
                            eos.export_error = Some(err.clone());
                        }
                        return Err(err);
                    }
                };
                let already_written = match std::fs::metadata(&replay_path) {
                    Ok(meta) if !meta.is_dir() => match std::fs::read(&replay_path) {
                        Ok(existing) if existing == bytes => true,
                        Ok(_) => {
                            let err = StructuredError::new(
                                "REPLAY_TARGET_EXISTS",
                                scrub_secret_text(&format!(
                                    "Replay file {} already exists for a different season; refusing to overwrite",
                                    replay_path.display()
                                )),
                                "Resume with `--resume <PATH> --save-dir <EMPTY_DIR>` (or move the existing replay file) to export into another directory; `.seal` was kept.",
                                false,
                            );
                            if let Some(eos) = &mut self.end_of_season {
                                eos.data.export_state = ReplayExportState::Failed;
                                eos.export_error = Some(err.clone());
                            }
                            return Err(err);
                        }
                        Err(read_err) => {
                            let err = StructuredError::new(
                                "TUI_REPLAY_EXPORT_FAILED",
                                scrub_secret_text(&format!(
                                    "Replay export failed reading existing {}: {read_err}",
                                    replay_path.display()
                                )),
                                "Check file permissions/path and press `e` or `Enter` to retry replay export.",
                                true,
                            );
                            if let Some(eos) = &mut self.end_of_season {
                                eos.data.export_state = ReplayExportState::Failed;
                                eos.export_error = Some(err.clone());
                            }
                            return Err(err);
                        }
                    },
                    Ok(_) | Err(_) => false,
                };
                if !already_written && let Err(io_err) = write_atomic_bytes(&replay_path, &bytes) {
                    let err = StructuredError::new(
                        "TUI_REPLAY_EXPORT_FAILED",
                        scrub_secret_text(&format!(
                            "Replay export failed at {}: {io_err}",
                            replay_path.display()
                        )),
                        "Check directory permissions/path and press `e` or `Enter` to retry replay export.",
                        true,
                    );
                    if let Some(eos) = &mut self.end_of_season {
                        eos.data.export_state = ReplayExportState::Failed;
                        eos.export_error = Some(err.clone());
                    }
                    return Err(err);
                }
                let mut seal_targets = vec![seal_path.clone()];
                if let Some(src_seal) = &self.resumed_seal_path
                    && src_seal != &seal_path
                    && !is_same_existing_file(src_seal, &seal_path)
                {
                    seal_targets.push(src_seal.clone());
                }
                for target_seal in &seal_targets {
                    if let Err(wipe_err) = self.wipe_seal_after_season_export(target_seal) {
                        let err = StructuredError::new(
                            "TUI_REPLAY_EXPORT_FAILED",
                            scrub_secret_text(&format!(
                                "Replay written at {}, but failed removing {}: {}",
                                replay_path.display(),
                                target_seal.display(),
                                wipe_err.message
                            )),
                            "Ensure `.seal` can be removed and retry replay export.",
                            true,
                        )
                        .with_cause(wipe_err.code);
                        if let Some(eos) = &mut self.end_of_season {
                            eos.data.export_state = ReplayExportState::Failed;
                            eos.export_error = Some(err.clone());
                        }
                        return Err(err);
                    }
                }
                if let Some(eos) = &mut self.end_of_season {
                    eos.data.export_state = ReplayExportState::Exported;
                    eos.export_error = None;
                }
                Ok(())
            }
            SeatIntentKind::ExportTranscript => {
                if self.host.phase() != TurnPhase::Completed {
                    return Err(host_error(
                        "INVALID_PHASE",
                        "refused ExportTranscript outside Completed phase",
                        Some(
                            "Reveal all mandates to finalize the season before exporting transcript.",
                        ),
                    ));
                }
                let (replay_path, _) = self.resolve_replay_and_seal_paths();
                let parent = replay_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let tx_path =
                    parent.join(format!("club-{}.transcript.json", self.host.table_id().0));
                let mut entries = Vec::new();
                for (seat_u8, msgs) in &self.local_delivered_whispers {
                    for msg in msgs {
                        entries.push(TranscriptRawEntry {
                            turn: msg.turn,
                            sub_round: msg.sub_round,
                            sender_seat: msg.sender_seat,
                            recipient_seat: Some(*seat_u8),
                            channel: "whisper".to_owned(),
                            header_summary: Some(format!("{:?}", msg.header)),
                            text: msg.capped_body.clone(),
                        });
                    }
                }
                for (seat_idx, note) in self.seat_notes.iter().enumerate() {
                    if !note.trim().is_empty() {
                        entries.push(TranscriptRawEntry {
                            turn: self.host.turn(),
                            sub_round: 0,
                            sender_seat: seat_idx as u8,
                            recipient_seat: None,
                            channel: "seat_note".to_owned(),
                            header_summary: None,
                            text: note.clone(),
                        });
                    }
                }
                let src = RemoteTranscriptSource {
                    table_id: self.host.table_id(),
                    perspective_seat: 0,
                    entries,
                };
                let bundle = build_scrubbed_transcript_bundle(&src, None);
                if let Err(io_err) = write_scrubbed_transcript_file(&tx_path, &bundle) {
                    let err = host_error(
                        "TUI_TRANSCRIPT_EXPORT_FAILED",
                        &scrub_tui_diagnostic_text(&io_err.to_string()),
                        Some("Verify `--save-dir` permissions and retry `t`."),
                    );
                    if let Some(eos) = &mut self.end_of_season {
                        eos.data.transcript_export_state = TranscriptExportState::Failed;
                        eos.transcript_export_error = Some(err.clone());
                    }
                    return Err(err);
                }
                if let Some(eos) = &mut self.end_of_season {
                    eos.data.transcript_export_state = TranscriptExportState::Exported;
                    eos.transcript_export_error = None;
                }
                Ok(())
            }
            _ => Err(host_error(
                "INVALID_PHASE",
                &format!(
                    "refused {:?}: not supported in post-season phase {:?}",
                    intent.kind,
                    self.host.phase()
                ),
                None,
            )),
        }
    }

    /// Builds one [`SeatObservation`] **by value** for `seat`, requests the Part A view model, and
    /// draws it onto `frame` via `ratatui`.
    #[cfg(test)]
    pub fn render_seat_frame(
        &self,
        frame: &mut Frame<'_>,
        seat: Seat,
        plain_codes: bool,
    ) -> Result<(), EngineError> {
        let obs = self.build_seat_observation(seat)?;
        let view = match &self.commodities {
            Some(map) => league_seat_ui::render_seat_with_commodities(&obs, map, plain_codes),
            None => league_seat_ui::render_seat(&obs),
        };
        draw_screen_view(frame, &view);
        Ok(())
    }

    fn seat_at_offset(&self, offset: usize) -> Option<Seat> {
        let n = usize::from(self.host.seat_count());
        if n == 0 || offset >= n {
            return None;
        }
        let start = usize::from(self.host.turn().saturating_sub(1)) % n;
        let idx = (start + offset) % n;
        u8::try_from(idx).ok().map(Seat)
    }

    fn run_bot_for_current_pass(&mut self, seat: Seat) -> Result<(), StructuredError> {
        #[cfg(test)]
        if let Some(action) = self.injected_bot_action.take() {
            self.host
                .apply_market_action(action)
                .map_err(|err| scrub_engine_error(&err))?;
        }
        let obs = self
            .host
            .observe_seat(seat)
            .map_err(|err| scrub_engine_error(&err))?;
        let mandate = *obs
            .own_mandate()
            .ok_or_else(|| host_error("MISSING_MANDATE", "missing bot mandate", None))?;
        let bot = ClubBot::new(self.host.bot_tie_seed());
        match self.pass {
            PassKind::SubPassA => {
                let actions = bot.plan_pass_a(&obs, &mandate);
                drop(obs);
                for action in actions {
                    self.host
                        .apply_market_action(action)
                        .map_err(|err| scrub_engine_error(&err))?;
                }
            }
            PassKind::SubPassB => {
                let (actions, bundle) = bot.plan_pass_b_and_bundle(&obs, &mandate);
                drop(obs);
                for action in actions {
                    self.host
                        .apply_market_action(action)
                        .map_err(|err| scrub_engine_error(&err))?;
                }
                let idx = usize::from(seat.0);
                self.pending_bundles[idx] = bundle;
                self.sub_pass_b_committed[idx] = true;
            }
        }
        Ok(())
    }

    pub(crate) fn advance_bots_without_curtain(&mut self) -> Result<(), StructuredError> {
        let n = usize::from(self.host.seat_count());
        while self.pass_offset < n {
            let Some(seat) = self.seat_at_offset(self.pass_offset) else {
                break;
            };
            if self.human_seats.get(usize::from(seat.0)).copied() == Some(true) {
                return Ok(());
            }
            self.run_bot_for_current_pass(seat)?;
            self.pass_offset += 1;
        }
        Ok(())
    }

    fn advance_after_human_lock(&mut self) -> Result<(), StructuredError> {
        let n = usize::from(self.host.seat_count());
        let has_any_human = self.human_seats.iter().any(|&h| h);
        if !has_any_human {
            return Ok(());
        }

        loop {
            while self.pass_offset < n {
                let seat = self.seat_at_offset(self.pass_offset).ok_or_else(|| {
                    host_error("INVALID_OFFSET", "seat offset out of range", None)
                })?;
                if self.human_seats[usize::from(seat.0)] {
                    self.open_curtain_for_seat(seat);
                    self.maybe_autosave()?;
                    return Ok(());
                }
                self.run_bot_for_current_pass(seat)?;
                self.pass_offset += 1;
            }

            match self.pass {
                PassKind::SubPassA => {
                    self.host
                        .begin_cancel_lock()
                        .map_err(|err| scrub_engine_error(&err))?;
                    self.pass = PassKind::SubPassB;
                    self.pass_offset = 0;
                }
                PassKind::SubPassB => {
                    let mut reveals = BTreeMap::new();
                    for s in 0..self.host.seat_count() {
                        let idx = usize::from(s);
                        let committed = std::mem::take(&mut self.sub_pass_b_committed[idx]);
                        let bundle = std::mem::take(&mut self.pending_bundles[idx]);
                        if committed {
                            let salt = ClubSessionCheckpoint::turn_reveal_salt(&self.host, Seat(s))
                                .map_err(|err| scrub_engine_error(&err))?;
                            reveals.insert(s, OrderReveal { bundle, salt });
                        }
                    }
                    self.host
                        .commit_and_reveal_all(&reveals)
                        .map_err(|err| scrub_engine_error(&err))?;
                    self.host
                        .sweep_turn()
                        .map_err(|err| scrub_engine_error(&err))?;
                    for state in &mut self.seat_states {
                        state.set_staged_bundle(SealedOrderBundle::default());
                    }
                    self.pass = PassKind::SubPassA;
                    self.pass_offset = 0;
                    if self.host.phase() != TurnPhase::TalkAndMarket {
                        self.curtain = None;
                        self.maybe_autosave()?;
                        return Ok(());
                    }
                    if let Some(coord) = &mut self.local_whisper_relay {
                        let next_turn = self.host.turn().max(1);
                        if coord.active_window().0 < next_turn {
                            if coord.pending_count() > 0 {
                                let rel = coord.release_sub_round().map_err(|e| {
                                    host_error(
                                        "WHISPER_TURN_FLUSH_FAILED",
                                        &scrub_tui_diagnostic_text(&e.to_string()),
                                        None,
                                    )
                                })?;
                                for batch in &rel.batches {
                                    if !batch.messages.is_empty() {
                                        self.local_delivered_whispers
                                            .entry(batch.recipient_seat)
                                            .or_default()
                                            .extend(batch.messages.iter().cloned());
                                    }
                                }
                                self.whisper_events.push(format!(
                                    "Turn T{} closed: released {} buffered whisper(s) from S{}.",
                                    rel.turn, rel.accepted_count, rel.sub_round
                                ));
                            }
                            coord.advance_window(next_turn, 1).map_err(|e| {
                                host_error(
                                    "WHISPER_WINDOW_ADVANCE_FAILED",
                                    &scrub_tui_diagnostic_text(&e.to_string()),
                                    None,
                                )
                            })?;
                        }
                    }
                    if self.local_whisper_relay.is_some() || self.whisper_client.is_some() {
                        self.poll_whisper_inbox();
                    }
                }
            }
        }
    }
}

pub(crate) fn parse_club_table_id_from_filename(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("club-")?;
    let digits = rest
        .strip_suffix(".save.json")
        .or_else(|| rest.strip_suffix(".replay.json"))
        .or_else(|| rest.strip_suffix(".seal"))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

pub(crate) fn is_same_existing_file(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a)
        .ok()
        .zip(std::fs::canonicalize(b).ok())
        .is_some_and(|(ca, cb)| ca == cb)
}

pub(crate) fn validate_resume_autosave_target(
    resumed_save: &Path,
    resumed_seal: &Path,
    target_dir: &Path,
    table_id: TableId,
    expected_completed_replay: Option<&[u8]>,
) -> Result<(PathBuf, PathBuf), StructuredError> {
    let base = format!("club-{}", table_id.0);
    let s_path = target_dir.join(format!("{base}.save.json"));
    let k_path = target_dir.join(format!("{base}.seal"));
    let r_path = target_dir.join(format!("{base}.replay.json"));

    // Decide whether the target is the same season by actual file identity on disk, never by file name.
    if is_same_existing_file(&s_path, resumed_save) && is_same_existing_file(&k_path, resumed_seal)
    {
        return Ok((resumed_save.to_path_buf(), resumed_seal.to_path_buf()));
    }

    if target_dir.exists() {
        let entries = std::fs::read_dir(target_dir).map_err(|err| {
            StructuredError::new(
                "SAVE_DIR_UNREADABLE",
                scrub_secret_text(&format!(
                    "failed inspecting save directory {}: {err}",
                    target_dir.display()
                )),
                "Check `--save-dir` permissions or pass a different directory.",
                false,
            )
        })?;
        let mut unfinished_seals: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                StructuredError::new(
                    "SAVE_DIR_UNREADABLE",
                    scrub_secret_text(&format!(
                        "failed iterating save directory {}: {err}",
                        target_dir.display()
                    )),
                    "Check `--save-dir` permissions or pass a different directory.",
                    false,
                )
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("club-")
                && name.ends_with(".seal")
                && !is_same_existing_file(&path, resumed_seal)
            {
                unfinished_seals.push(name);
            }
        }
        if !unfinished_seals.is_empty() {
            unfinished_seals.sort();
            let seal_name = &unfinished_seals[0];
            return Err(StructuredError::new(
                "UNFINISHED_SEASON_EXISTS",
                scrub_secret_text(&format!(
                    "unfinished season `{seal_name}` already exists in {}; refusing to overwrite",
                    target_dir.display()
                )),
                "Resume without `--save-dir` to save in place, choose an empty/different `--save-dir`, or finish & export the other directory's season first.",
                false,
            ));
        }
        let replay_conflicts = if r_path.exists() {
            match expected_completed_replay {
                Some(expected) => {
                    !std::fs::metadata(&r_path).is_ok_and(|meta| meta.is_file())
                        || !std::fs::read(&r_path).is_ok_and(|existing| existing == expected)
                }
                None => true,
            }
        } else {
            false
        };
        if (k_path.exists() && !is_same_existing_file(&k_path, resumed_seal))
            || (s_path.exists() && !is_same_existing_file(&s_path, resumed_save))
            || replay_conflicts
        {
            return Err(StructuredError::new(
                "SEASON_SAVE_EXISTS",
                scrub_secret_text(&format!(
                    "season archive for `{base}` already exists in {}; refusing to overwrite",
                    target_dir.display()
                )),
                "Resume without `--save-dir` to save in place, or choose an empty/different `--save-dir`.",
                false,
            ));
        }
    }

    Ok((s_path, k_path))
}

pub(crate) fn inspect_save_dir_for_new_season(dir: &Path) -> Result<TableId, StructuredError> {
    if !dir.exists() {
        return Ok(TableId(1));
    }
    let entries = std::fs::read_dir(dir).map_err(|err| {
        StructuredError::new(
            "SAVE_DIR_UNREADABLE",
            scrub_secret_text(&format!(
                "failed inspecting save directory {}: {err}",
                dir.display()
            )),
            "Check `--save-dir` permissions or pass a different directory.",
            false,
        )
    })?;
    let mut unfinished_seals: Vec<String> = Vec::new();
    let mut max_id: Option<u64> = None;
    for entry in entries {
        let entry = entry.map_err(|err| {
            StructuredError::new(
                "SAVE_DIR_UNREADABLE",
                scrub_secret_text(&format!(
                    "failed iterating save directory {}: {err}",
                    dir.display()
                )),
                "Check `--save-dir` permissions or pass a different directory.",
                false,
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("club-") && name.ends_with(".seal") {
            unfinished_seals.push(name.clone());
        }
        if let Some(id) = parse_club_table_id_from_filename(&name) {
            max_id = Some(max_id.map_or(id, |m| m.max(id)));
        }
    }
    if !unfinished_seals.is_empty() {
        unfinished_seals.sort();
        let seal_name = &unfinished_seals[0];
        return Err(StructuredError::new(
            "UNFINISHED_SEASON_EXISTS",
            scrub_secret_text(&format!(
                "unfinished season `{seal_name}` already exists in {}; refusing to overwrite",
                dir.display()
            )),
            "Resume it with `--resume <PATH>`, finish & export its replay if completed, or choose another `--save-dir`.",
            false,
        ));
    }
    let next = max_id.map_or(1, |m| m.saturating_add(1)).max(1);
    Ok(TableId(next))
}

fn check_explicit_table_slot_in_dir(dir: &Path, table_id: TableId) -> Result<(), StructuredError> {
    let _ = inspect_save_dir_for_new_season(dir)?;
    if dir.exists() {
        let base = format!("club-{}", table_id.0);
        if dir.join(format!("{base}.save.json")).exists()
            || dir.join(format!("{base}.seal")).exists()
            || dir.join(format!("{base}.replay.json")).exists()
        {
            return Err(StructuredError::new(
                "SEASON_SAVE_EXISTS",
                scrub_secret_text(&format!(
                    "table `{base}` already exists in {}; refusing to overwrite",
                    dir.display()
                )),
                "Choose another `--save-dir` or start without an explicit occupied TableId.",
                false,
            ));
        }
    }
    Ok(())
}

/// Interactive Club Mode pre-game Lobby host session (`docs/club-mode-design.md` §1.2).
///
/// Holds zero `ClubHost`, mandate, salt, or VRF state until `validate_and_start` validates every
/// Lobby parameter, enforces CLI flag precedence (`CLI > Lobby`), refuses overwriting any existing
/// unfinished `.seal` in `save_dir`, and opens the first human seat's Privacy Curtain strictly via
/// [`TuiHostSession::open_initial_curtain_for_active_human`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyHostSession {
    state: LobbyState,
    overrides: LobbyCliOverrides,
    quit_requested: bool,
    last_error: Option<StructuredError>,
}

impl LobbyHostSession {
    /// Creates a new Club Mode Lobby session displaying any CLI override flags.
    #[must_use]
    pub fn new(overrides: LobbyCliOverrides) -> Self {
        Self {
            state: LobbyState::new(),
            overrides,
            quit_requested: false,
            last_error: None,
        }
    }

    /// Returns the pure Lobby UI state.
    #[cfg(test)]
    #[must_use]
    pub const fn state(&self) -> &LobbyState {
        &self.state
    }

    /// Mutable access to Lobby UI state for deterministic host tests.
    #[cfg(test)]
    pub(crate) fn state_mut(&mut self) -> &mut LobbyState {
        &mut self.state
    }

    /// Returns the latest scrubbed validation refusal, if any.
    #[cfg(test)]
    #[must_use]
    pub const fn last_error(&self) -> Option<&StructuredError> {
        self.last_error.as_ref()
    }

    /// Returns whether the user asked to quit the Lobby without starting a table.
    #[must_use]
    pub const fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    fn record_refusal(&mut self, mut err: StructuredError) -> StructuredError {
        err.message = scrub_secret_text(&err.message);
        self.last_error = Some(err.clone());
        err
    }

    fn fail(&mut self, code: &'static str, raw_msg: &str, hint: &'static str) -> StructuredError {
        self.record_refusal(StructuredError::new(
            code,
            scrub_secret_text(raw_msg),
            hint,
            false,
        ))
    }

    /// Builds the current Lobby [`SeatScreenView`], overlaying any scrubbed refusal banner.
    #[must_use]
    pub fn build_view(&self, viewport: ViewportSize) -> SeatScreenView {
        let mut view = league_seat_ui::render_lobby_screen(&self.state, self.overrides, viewport);
        if let Some(err) = &self.last_error
            && let Some(status) = &mut view.status_line
        {
            let banner = scrub_secret_text(&format!("▼ REFUSED [{}]: {}", err.code, err.message));
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                banner,
                ViewStyle::plain().with_fg(ViewColor::Red).bold(),
            )]));
        }
        league_seat_ui::apply_accessibility(
            view,
            self.overrides.no_color || self.overrides.screen_reader,
            false,
        )
    }

    /// Renders the Lobby screen onto `frame`.
    pub fn render_frame(&self, frame: &mut Frame<'_>) {
        let vp = ViewportSize::new(frame.area().width, frame.area().height);
        let view = self.build_view(vp);
        draw_screen_view(frame, &view);
    }

    /// Processes one key event inside the Lobby and returns the resulting [`LobbyAction`].
    pub fn handle_key_event(&mut self, key: SeatKeyEvent, viewport: ViewportSize) -> LobbyAction {
        self.last_error = None;
        let step =
            league_seat_ui::handle_lobby_key(self.state.clone(), self.overrides, viewport, key);
        self.state = step.state;
        if step.action == LobbyAction::Quit {
            self.quit_requested = true;
        }
        step.action
    }

    /// Validates all Lobby settings (`dev` seed only, `4..=6` seats, `>= 1` human, valid clock),
    /// allocates the next free `TableId` inside `save_dir` (refusing `UNFINISHED_SEASON_EXISTS` if
    /// any `club-*.seal` still exists there), enforces CLI overrides, builds [`TuiHostSession`],
    /// and opens Seat 0's Curtain cleanly via `open_curtain_for_seat`.
    pub(crate) fn validate_and_start_in_dir(
        &mut self,
        bot_tie_seed: u64,
        save_dir: Option<&Path>,
    ) -> Result<TuiHostSession, StructuredError> {
        let table_id = match save_dir {
            Some(dir) => {
                inspect_save_dir_for_new_season(dir).map_err(|err| self.record_refusal(err))?
            }
            None => TableId(1),
        };
        self.validate_state_and_start(table_id, bot_tie_seed, save_dir, false)
    }

    /// Validates all Lobby settings (`dev` seed only, `4..=6` seats, `>= 1` human, valid clock),
    /// refuses overwriting any existing unfinished `.seal` or `club-<table_id>.*` files in `save_dir`,
    /// enforces CLI overrides (`--turn-clock`, `--untimed`, `--pins`), builds the [`TuiHostSession`],
    /// and opens the first human seat's Curtain cleanly via `open_curtain_for_seat`.
    #[cfg(test)]
    pub fn validate_and_start(
        &mut self,
        table_id: TableId,
        bot_tie_seed: u64,
        save_dir: Option<&Path>,
    ) -> Result<TuiHostSession, StructuredError> {
        self.validate_state_and_start(table_id, bot_tie_seed, save_dir, true)
    }

    fn validate_state_and_start(
        &mut self,
        table_id: TableId,
        bot_tie_seed: u64,
        save_dir: Option<&Path>,
        check_explicit_dir: bool,
    ) -> Result<TuiHostSession, StructuredError> {
        let seat_count = self.state.seat_count();
        let humans = self.state.human_seat_indices();
        let seed_raw = self.state.seed_text().trim().to_owned();
        let lobby_untimed = self.state.untimed();
        let lobby_clock_secs = self.state.turn_clock_secs();
        let lobby_pins = self.state.pins_enabled();
        self.validate_params_and_start_inner(
            seat_count,
            &humans,
            &seed_raw,
            lobby_untimed,
            lobby_clock_secs,
            lobby_pins,
            table_id,
            bot_tie_seed,
            save_dir,
            check_explicit_dir,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_params_and_start(
        &mut self,
        seat_count: u8,
        humans: &[u8],
        seed_raw: &str,
        lobby_untimed: bool,
        lobby_clock_secs: u16,
        lobby_pins: bool,
        table_id: TableId,
        bot_tie_seed: u64,
        save_dir: Option<&Path>,
    ) -> Result<TuiHostSession, StructuredError> {
        self.validate_params_and_start_inner(
            seat_count,
            humans,
            seed_raw,
            lobby_untimed,
            lobby_clock_secs,
            lobby_pins,
            table_id,
            bot_tie_seed,
            save_dir,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_params_and_start_inner(
        &mut self,
        seat_count: u8,
        humans: &[u8],
        seed_raw: &str,
        lobby_untimed: bool,
        lobby_clock_secs: u16,
        lobby_pins: bool,
        table_id: TableId,
        bot_tie_seed: u64,
        save_dir: Option<&Path>,
        check_explicit_dir: bool,
    ) -> Result<TuiHostSession, StructuredError> {
        if check_explicit_dir && let Some(dir) = save_dir {
            check_explicit_table_slot_in_dir(dir, table_id)
                .map_err(|err| self.record_refusal(err))?;
        }
        let sc = match seat_count {
            4 => SeatCount::Four,
            5 => SeatCount::Five,
            6 => SeatCount::Six,
            other => {
                return Err(self.fail(
                    "INVALID_SEAT_COUNT",
                    &format!("invalid seat_count {other}: expected 4, 5, or 6"),
                    "Set Lobby seat count to 4, 5, or 6.",
                ));
            }
        };
        if humans.is_empty() {
            return Err(self.fail(
                "NO_HUMAN_SEATS",
                "at least one seat must be Human to play Club Mode in league-tui",
                "Toggle at least one seat from ClubBot to Human before starting.",
            ));
        }

        let seed_trimmed = seed_raw.trim();
        let seed = seed_trimmed.parse::<u64>().map_err(|_| {
            self.fail(
                "INVALID_SEED_SYNTAX",
                &format!(
                    "invalid layout seed `{seed_trimmed}` (expected decimal integer in 0..=9999)"
                ),
                "Enter a clear integer seed in the dev pool (0..=9999).",
            )
        })?;
        if is_reserved_test_seed(seed) {
            let desc = if seed >= (1_u64 << 63) {
                format!(
                    "sealed-range digest={}",
                    league_core::layout_seed_digest(seed)
                )
            } else {
                seed.to_string()
            };
            return Err(self.fail(
                "RESERVED_SEED_FORBIDDEN",
                &format!("reserved test seed {desc} is forbidden for Club Mode tables"),
                "Select a non-reserved dev pool seed in 0..=9999.",
            ));
        }
        if seed_pool(seed) != SeedPool::Dev {
            return Err(self.fail(
                "SEED_POOL_MISMATCH",
                &format!(
                    "seed {seed} belongs to {:?}; Club Mode accepts SeedPool::Dev (0..=9999) only",
                    seed_pool(seed)
                ),
                "Select a dev pool seed in 0..=9999.",
            ));
        }

        let effective_clock = if self.overrides.untimed {
            None
        } else if let Some(cli_secs) = self.overrides.turn_clock_secs {
            if !(180..=300).contains(&cli_secs) {
                return Err(self.fail(
                    "INVALID_TURN_CLOCK",
                    &format!("turn clock {cli_secs} out of range (expected 180..=300 seconds)"),
                    "Specify a whole-turn budget in 180..=300 seconds or enable Untimed.",
                ));
            }
            Some(cli_secs)
        } else if lobby_untimed {
            None
        } else {
            if !(180..=300).contains(&lobby_clock_secs) {
                return Err(self.fail(
                    "INVALID_TURN_CLOCK",
                    &format!(
                        "turn clock {lobby_clock_secs} out of range (expected 180..=300 seconds)"
                    ),
                    "Choose a whole-turn budget in 180..=300 seconds or toggle Untimed.",
                ));
            }
            Some(lobby_clock_secs)
        };

        let cfg = GeneratorConfig {
            seat_count: Some(sc),
            ..GeneratorConfig::default()
        };
        let opts = TableSetupOptions {
            purpose: TablePurpose::Dev,
            training_logged: false,
        };
        let (checked, _, _) = generate_ring_table_for_setup(seed, opts, &cfg).map_err(|err| {
            let structured = err.to_structured_error();
            self.record_refusal(structured)
        })?;
        let ring = checked.into_clear_table().ok_or_else(|| {
            self.fail(
                "SEED_POOL_MISMATCH",
                "generated RingTable missing clear dev seed",
                "Select a clear dev pool seed in 0..=9999.",
            )
        })?;

        let mut session = TuiHostSession::from_ring_table(&ring, table_id, humans, bot_tie_seed)
            .map_err(|err| self.record_refusal(err.to_structured_error()))?;
        session.configure_accessibility(self.overrides.no_color, self.overrides.screen_reader);
        session.configure_turn_clock(effective_clock);
        if self.overrides.pins_enabled || lobby_pins {
            session.enable_seat_pins();
        }
        session.open_initial_curtain_for_active_human();
        if let Some(dir) = save_dir {
            let base = format!("club-{}", table_id.0);
            session.enable_autosave(
                dir.join(format!("{base}.save.json")),
                dir.join(format!("{base}.seal")),
            );
            session
                .maybe_autosave()
                .map_err(|err| self.record_refusal(err))?;
        }
        Ok(session)
    }
}

fn parse_script_key_event(raw: &str) -> Result<SeatKeyEvent, TuiError> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("Ctrl+")
        .or_else(|| trimmed.strip_prefix("ctrl+"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return Ok(SeatKeyEvent {
                code: SeatKeyCode::Char(ch),
                modifiers: SeatKeyModifiers::CTRL,
                is_repeat: false,
            });
        }
    }
    let code = match trimmed {
        "Enter" => SeatKeyCode::Enter,
        "Esc" => SeatKeyCode::Esc,
        "Tab" => SeatKeyCode::Tab,
        "BackTab" => SeatKeyCode::BackTab,
        "Backspace" => SeatKeyCode::Backspace,
        "Up" => SeatKeyCode::Up,
        "Down" => SeatKeyCode::Down,
        "Left" => SeatKeyCode::Left,
        "Right" => SeatKeyCode::Right,
        "PageUp" => SeatKeyCode::PageUp,
        "PageDown" => SeatKeyCode::PageDown,
        "Home" => SeatKeyCode::Home,
        "F2" => SeatKeyCode::F(2),
        "F3" => SeatKeyCode::F(3),
        "F6" => SeatKeyCode::F(6),
        "Space" => SeatKeyCode::Char(' '),
        other => {
            let mut chars = other.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => SeatKeyCode::Char(ch),
                _ => {
                    return Err(TuiError::InvalidUsage(format!(
                        "unsupported scripted key `{trimmed}`"
                    )));
                }
            }
        }
    };
    Ok(SeatKeyEvent {
        code,
        modifiers: SeatKeyModifiers::NONE,
        is_repeat: false,
    })
}

fn test_backend_buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn create_terminal<B: ratatui::backend::Backend>(backend: B) -> Result<Terminal<B>, TuiError>
where
    B::Error: fmt::Display,
{
    Terminal::new(backend)
        .map_err(|e| TuiError::TerminalIo(scrub_tui_diagnostic_text(&e.to_string())))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_scripted_session(
    save_dir: Option<&Path>,
    table_id: u64,
    seat: u8,
    whisper_relay_url: Option<&str>,
    ledger_proof_path: Option<&Path>,
    script_path: &Path,
    frames_out_path: Option<&Path>,
    no_color: bool,
    screen_reader: bool,
    diag_sink: &mut TuiDiagnosticSink,
) -> Result<(), TuiError> {
    if seat >= 6 {
        return Err(TuiError::InvalidUsage(format!(
            "--seat {seat} out of range (expected 0..=5)"
        )));
    }
    let seat_count = if seat >= 4 {
        SeatCount::Six
    } else {
        SeatCount::Four
    };
    let cfg = GeneratorConfig {
        seat_count: Some(seat_count),
        ..GeneratorConfig::default()
    };
    let setup_opts = TableSetupOptions {
        purpose: TablePurpose::Dev,
        training_logged: false,
    };
    let mut ring_opt = None;
    for candidate_seed in 1_u64..1_000 {
        if is_reserved_test_seed(candidate_seed) || seed_pool(candidate_seed) != SeedPool::Dev {
            continue;
        }
        if let Ok((checked, _, _)) = generate_ring_table_for_setup(candidate_seed, setup_opts, &cfg)
            && let Some(t) = checked.into_clear_table()
        {
            ring_opt = Some(t);
            break;
        }
    }
    let Some(ring) = ring_opt else {
        return Err(TuiError::TerminalIo(
            "failed to generate deterministic dev table for scripted session".to_owned(),
        ));
    };

    let mut session = TuiHostSession::from_ring_table(&ring, TableId(table_id), &[seat], 1)
        .map_err(|e| TuiError::SessionHalted(e.to_structured_error()))?;
    session
        .advance_bots_without_curtain()
        .map_err(TuiError::SessionHalted)?;
    session.configure_accessibility(no_color, screen_reader);

    let ledger_proof = match ledger_proof_path {
        Some(path) => Some(
            load_ledger_proof_file(path)
                .map_err(|e| TuiError::InvalidUsage(scrub_tui_diagnostic_text(&e.to_string())))?,
        ),
        None => None,
    };
    let save_root = save_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    session
        .configure_diplomacy(Some(&save_root), whisper_relay_url, ledger_proof)
        .map_err(TuiError::SessionHalted)?;

    let spec = load_tui_script_file(script_path)
        .map_err(|e| TuiError::InvalidUsage(scrub_tui_diagnostic_text(&e.to_string())))?;

    let mut terminal = create_terminal(TestBackend::new(120, 40))?;
    let vp = ViewportSize::new(120, 40);
    let mut frames = Vec::new();

    diag_sink.emit(
        LogLevel::Normal,
        &format!("scripted session started table={} seat={seat}", table_id),
    );

    for step in &spec.steps {
        match step {
            TuiScriptOp::Key { key } => {
                let ev = parse_script_key_event(key)?;
                session
                    .handle_key_event(ev, vp)
                    .map_err(TuiError::SessionHalted)?;
            }
            TuiScriptOp::TypeText { text } => {
                for ch in text.chars() {
                    session
                        .handle_key_event(
                            SeatKeyEvent {
                                code: SeatKeyCode::Char(ch),
                                modifiers: SeatKeyModifiers::NONE,
                                is_repeat: false,
                            },
                            vp,
                        )
                        .map_err(TuiError::SessionHalted)?;
                }
            }
            TuiScriptOp::PollInbox => {
                session.poll_whisper_inbox();
            }
            TuiScriptOp::Capture { tag } => {
                session.poll_whisper_inbox();
                let mut draw_err: Option<String> = None;
                let draw_res = terminal.draw(|f| {
                    if let Err(err) = session.render_current_frame(f) {
                        draw_err = Some(scrub_tui_diagnostic_text(&err.to_string()));
                    }
                });
                if draw_res.is_err() {
                    return Err(TuiError::TerminalIo(
                        "headless TestBackend draw error".to_owned(),
                    ));
                }
                if let Some(msg) = draw_err {
                    return Err(TuiError::TerminalIo(msg));
                }
                frames.push(league_relay::CapturedFrameRecord {
                    tag: tag.clone(),
                    no_color,
                    screen_reader,
                    text: test_backend_buffer_text(&terminal),
                });
            }
            TuiScriptOp::SubmitTurn
            | TuiScriptOp::WaitTurnAdvance { .. }
            | TuiScriptOp::AutoPlayRemoteSeason { .. } => {
                return Err(TuiError::InvalidUsage(
                    "remote turn script steps (submit_turn / wait_turn_advance / auto_play_remote_season) require --join <URL>".to_owned(),
                ));
            }
        }
    }

    let pubkey_hex = session
        .registered_pubkeys
        .get(&seat)
        .cloned()
        .unwrap_or_default();
    let keystore_dir = session
        .whisper_keystore
        .as_ref()
        .map(|ks| ks.dir().display().to_string())
        .unwrap_or_default();
    let report = TuiScriptReport {
        seat,
        table_id,
        pubkey_hex,
        keystore_dir,
        frames,
        whisper_events: session.whisper_events.clone(),
    };
    if let Some(out_path) = frames_out_path {
        write_tui_script_report(out_path, &report)
            .map_err(|e| TuiError::TerminalIo(scrub_tui_diagnostic_text(&e.to_string())))?;
    }
    diag_sink.emit(
        LogLevel::Normal,
        &format!("scripted session finished table={} seat={seat}", table_id),
    );
    Ok(())
}

const REMOTE_POLL_BASE_INTERVAL: Duration = Duration::from_millis(100);
const REMOTE_POLL_INITIAL_FAIL_BACKOFF: Duration = Duration::from_millis(500);
const REMOTE_POLL_MAX_BACKOFF: Duration = Duration::from_secs(15);

/// Outcome of [`RemoteTuiSession::refresh_state_if_due`] for bounded poll backoff and diagnostics.
pub(crate) enum RemotePollOutcome {
    NotDue,
    UpToDate {
        recovered_from_failures: u32,
    },
    Failed {
        err: StructuredError,
        consecutive_failures: u32,
    },
}

fn remote_poll_interval(consecutive_failures: u32) -> Duration {
    if consecutive_failures == 0 {
        return REMOTE_POLL_BASE_INTERVAL;
    }
    let shift = consecutive_failures.saturating_sub(1).min(5);
    let mult = 1_u32 << shift;
    REMOTE_POLL_INITIAL_FAIL_BACKOFF
        .saturating_mul(mult)
        .min(REMOTE_POLL_MAX_BACKOFF)
}

fn format_retry_interval(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        format!("{}s", d.as_secs())
    }
}

/// Remote Game Mode `--join` terminal host wrapping [`GameTableLoopbackClient`], `.league/`
/// signing keys via [`LocalKeyStore`], and host-verified [`ClubHost::observe_remote_seat`].
pub(crate) struct RemoteTuiSession {
    client: GameTableLoopbackClient,
    keystore: LocalKeyStore,
    save_dir: PathBuf,
    seat: u8,
    pubkey_hex: String,
    snapshot: RemoteTableSnapshot,
    seat_state: SeatUiState,
    eos_ui_state: EndOfSeasonUiState,
    staged_bundle: SealedOrderBundle,
    market_seq: u64,
    whisper_next_seq: BTreeMap<(u8, u8), u64>,
    whisper_statuses: Option<WhisperDeskStatus>,
    whisper_events: Vec<String>,
    last_error: Option<StructuredError>,
    poll_alert_active: bool,
    poll_recovered_until: Option<std::time::Instant>,
    resume_status_notice: Option<(String, std::time::Instant)>,
    last_poll_at: std::time::Instant,
    last_poll_attempt_at: std::time::Instant,
    consecutive_poll_failures: u32,
    replay_exported: bool,
    replay_export_error: Option<StructuredError>,
    transcript_exported: bool,
    export_transcript_on_complete: bool,
    auto_transcript_attempted: bool,
    transcript_export_error: Option<StructuredError>,
    export_transcript_path: Option<PathBuf>,
    no_color: bool,
    screen_reader: bool,
    last_persisted_swept_turns: u8,
    post_submit_turn_unseen: bool,
    quit_requested: bool,
}

impl RemoteTuiSession {
    /// Connects to `join_url` (`https://` remote or loopback `http://`), authenticates seat `seat`
    /// (`SeatIdentity::Human`) with `(table_id, seat)`'s `.league/` Ed25519 key, and restores any
    /// `.resume.json` sidecar.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn connect(
        join_url: &str,
        allow_loopback_http: bool,
        seat: u8,
        save_dir: &Path,
        expected_preset: Option<TurnPacePreset>,
        export_transcript_flag: bool,
        export_transcript_path: Option<PathBuf>,
        no_color: bool,
        screen_reader: bool,
    ) -> Result<Self, TuiError> {
        let client =
            GameTableLoopbackClient::connect_with_options(join_url, allow_loopback_http)
                .map_err(|e| TuiError::InvalidUsage(scrub_tui_diagnostic_text(&e.to_string())))?;
        let info = client
            .fetch_table_info()
            .map_err(|e| TuiError::SessionHalted(e.to_structured_error()))?;
        if let Some(expected) = expected_preset
            && info.preset != expected
        {
            return Err(TuiError::InvalidUsage(format!(
                "remote table preset `{}` does not match requested `--preset {}`",
                info.preset.cli_name(),
                expected.cli_name()
            )));
        }
        let Some(live_identity) = info.seat_identities.get(usize::from(seat)).copied() else {
            return Err(TuiError::InvalidUsage(format!(
                "--seat {seat} out of range for remote table seat_count {}",
                info.seat_count
            )));
        };
        let initial_identity = info
            .initial_seat_identities
            .get(usize::from(seat))
            .copied()
            .unwrap_or(live_identity);
        let bound_key_exists = save_dir
            .join(league_relay::LEAGUE_KEYSTORE_DIR_NAME)
            .join(format!(
                "table-{}-seat-{seat}.ed25519.json",
                info.table_id.0
            ))
            .is_file();
        let can_claim_human = live_identity == SeatIdentity::Human
            || (initial_identity == SeatIdentity::Human
                && (bound_key_exists || info.phase == TurnPhase::Completed));
        if !can_claim_human {
            return Err(TuiError::InvalidUsage(format!(
                "remote seat {seat} is {:?} (initial {:?}); league-tui --join claims SeatIdentity::Human seats (use league-relay --join for disclosed AI seats)",
                live_identity, initial_identity
            )));
        }
        let mut keystore = LocalKeyStore::open(save_dir)
            .map_err(|e| TuiError::SessionHalted(e.to_structured_error()))?;
        let (pubkey_hex, snapshot) = client
            .join_seat(&mut keystore, info.table_id, seat, SeatIdentity::Human)
            .map_err(|e| TuiError::SessionHalted(e.to_structured_error()))?;

        let resume = load_remote_resume_state(save_dir, info.table_id, seat)
            .map_err(|e| TuiError::SaveLoadFailed(e.to_structured_error()))?;

        let initial_swept_turns = resume.as_ref().map_or(0, |r| r.last_seen_swept_turns);

        let mut seat_state = SeatUiState::default();
        seat_state.set_no_color(no_color);
        seat_state.set_screen_reader(screen_reader);
        seat_state.set_remote_mode(true);
        seat_state.set_clock_display(snapshot.clock);
        seat_state.set_whisper_inbox(snapshot.whisper_inbox.clone());
        seat_state.set_ledger_proof(Some(snapshot.ledger_proof.clone()));
        if let Some(ref res) = resume {
            for ch in res.vault_notes.chars() {
                seat_state.apply_note_key(SeatKeyEvent::new(
                    SeatKeyCode::Char(ch),
                    SeatKeyModifiers::NONE,
                ));
            }
            if let Some(ref env) = snapshot.observation
                && env.public_receipts.len() > usize::from(res.last_seen_swept_turns)
            {
                seat_state.set_resume_digest_open(true);
            }
        }

        let mut eos_ui_state = EndOfSeasonUiState::new();
        eos_ui_state.set_no_color(no_color);
        eos_ui_state.set_screen_reader(screen_reader);

        let initial_events = resume
            .as_ref()
            .map(|r| {
                vec![format!(
                    "resumed seat={seat} last_seen_swept_turns={}",
                    r.last_seen_swept_turns
                )]
            })
            .unwrap_or_default();

        let connected_at = std::time::Instant::now();
        let resume_status_notice = resume.as_ref().and_then(|res| {
            if res.vault_notes.is_empty() {
                None
            } else {
                Some((
                    format!(
                        "= Resumed from .resume.json — restored saved vault notes ({} chars)",
                        res.vault_notes.chars().count()
                    ),
                    connected_at + Duration::from_secs(8),
                ))
            }
        });
        let mut session = Self {
            client,
            keystore,
            save_dir: save_dir.to_path_buf(),
            seat,
            pubkey_hex,
            snapshot,
            seat_state,
            eos_ui_state,
            staged_bundle: SealedOrderBundle::default(),
            market_seq: 0,
            whisper_next_seq: BTreeMap::new(),
            whisper_statuses: None,
            whisper_events: initial_events,
            last_error: None,
            poll_alert_active: false,
            poll_recovered_until: None,
            resume_status_notice,
            last_poll_at: connected_at,
            last_poll_attempt_at: connected_at,
            consecutive_poll_failures: 0,
            replay_exported: false,
            replay_export_error: None,
            transcript_exported: false,
            export_transcript_on_complete: export_transcript_flag,
            auto_transcript_attempted: false,
            transcript_export_error: None,
            export_transcript_path,
            no_color,
            screen_reader,
            last_persisted_swept_turns: initial_swept_turns,
            post_submit_turn_unseen: false,
            quit_requested: false,
        };
        session.maybe_auto_export_transcript();
        Ok(session)
    }

    #[must_use]
    pub(crate) const fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    #[must_use]
    pub(crate) fn metadata_summary(&self) -> String {
        format!(
            "table={} seat={} preset={} turn={} completed={}",
            self.snapshot.table_id.0,
            self.seat,
            self.snapshot.preset.cli_name(),
            self.current_turn(),
            self.is_completed()
        )
    }

    #[must_use]
    fn current_turn(&self) -> u8 {
        if let Some(ref env) = self.snapshot.observation {
            env.preview.turn
        } else if let Some(ref eos) = self.snapshot.end_of_season {
            eos.closed_turn.0
        } else {
            0
        }
    }

    #[must_use]
    fn is_completed(&self) -> bool {
        self.snapshot.end_of_season.is_some()
    }

    #[must_use]
    fn active_talk_turn(&self) -> Option<u8> {
        self.snapshot
            .observation
            .as_ref()
            .filter(|env| env.preview.phase == TurnPhase::TalkAndMarket)
            .map(|env| env.preview.turn)
    }

    #[must_use]
    const fn seat_submitted_this_turn(&self) -> bool {
        self.snapshot.seat_submitted_this_turn
    }

    fn set_whisper_status(&mut self, status: WhisperDeskStatus) {
        self.whisper_statuses = Some(status.clone());
        self.seat_state.set_whisper_status(Some(status));
    }

    fn sync_from_snapshot(&mut self, next: RemoteTableSnapshot) {
        let had_eos = self.snapshot.end_of_season.is_some();
        let prev_turn = self.snapshot.observation.as_ref().map(|e| e.preview.turn);
        let next_turn = next.observation.as_ref().map(|e| e.preview.turn);
        if prev_turn != next_turn {
            self.staged_bundle = SealedOrderBundle::default();
            self.seat_state
                .set_staged_bundle(SealedOrderBundle::default());
        }
        self.seat_state.set_clock_display(next.clock);
        let mut inbox = next.whisper_inbox.clone();
        if inbox.last_status.is_none() {
            inbox.last_status = self.whisper_statuses.clone();
        }
        self.seat_state.set_whisper_inbox(inbox);
        self.seat_state
            .set_ledger_proof(Some(next.ledger_proof.clone()));
        self.snapshot = next;
        let synced_at = std::time::Instant::now();
        self.last_poll_at = synced_at;
        self.last_poll_attempt_at = synced_at;
        self.consecutive_poll_failures = 0;
        if self.poll_alert_active {
            self.last_error = None;
            self.poll_alert_active = false;
            self.poll_recovered_until = Some(synced_at + Duration::from_secs(6));
        }
        if !had_eos && self.snapshot.end_of_season.is_some() {
            self.maybe_auto_export_transcript();
        }
    }

    pub(crate) fn maybe_auto_export_transcript(&mut self) {
        if !self.export_transcript_on_complete
            || self.snapshot.end_of_season.is_none()
            || self.transcript_exported
            || self.auto_transcript_attempted
        {
            return;
        }
        self.auto_transcript_attempted = true;
        match self.export_transcript(None) {
            Ok(_) => {
                self.transcript_export_error = None;
            }
            Err(err) => {
                self.last_error = Some(err.clone());
                self.transcript_export_error = Some(err);
            }
        }
    }

    #[must_use]
    pub(crate) fn terminal_tui_error(&self) -> Option<TuiError> {
        if self.is_completed() {
            if !self.replay_exported
                && let Some(err) = &self.replay_export_error
            {
                return Some(TuiError::PostSeasonExportFailed(err.clone()));
            }
            if !self.transcript_exported
                && let Some(err) = &self.transcript_export_error
            {
                return Some(TuiError::PostSeasonExportFailed(err.clone()));
            }
        }
        None
    }

    pub(crate) fn refresh_state(&mut self) -> Result<(), TuiError> {
        self.last_poll_attempt_at = std::time::Instant::now();
        match self
            .client
            .fetch_state(&mut self.keystore, self.snapshot.table_id, self.seat)
        {
            Ok(snap) => {
                self.sync_from_snapshot(snap);
                Ok(())
            }
            Err(err) => {
                let failed_at = std::time::Instant::now();
                self.last_poll_attempt_at = failed_at;
                self.consecutive_poll_failures = self.consecutive_poll_failures.saturating_add(1);
                let structured = err.to_structured_error();
                self.last_error = Some(structured.clone());
                self.poll_alert_active = true;
                self.poll_recovered_until = None;
                Err(TuiError::SessionHalted(structured))
            }
        }
    }

    pub(crate) fn refresh_state_if_due(&mut self) -> RemotePollOutcome {
        let interval = remote_poll_interval(self.consecutive_poll_failures);
        if self.last_poll_attempt_at.elapsed() < interval {
            return RemotePollOutcome::NotDue;
        }
        let prev_failures = self.consecutive_poll_failures;
        match self.refresh_state() {
            Ok(()) => RemotePollOutcome::UpToDate {
                recovered_from_failures: prev_failures,
            },
            Err(tui_err) => RemotePollOutcome::Failed {
                err: tui_err.to_structured_error(),
                consecutive_failures: self.consecutive_poll_failures,
            },
        }
    }

    fn is_poll_recovered_active(&self) -> bool {
        self.poll_recovered_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    fn active_resume_notice(&self) -> Option<&str> {
        self.resume_status_notice
            .as_ref()
            .and_then(|(msg, until)| (std::time::Instant::now() < *until).then_some(msg.as_str()))
    }

    fn attach_session_alert(
        &self,
        view: &mut SeatScreenView,
        err: Option<&StructuredError>,
        is_poll_err: bool,
    ) {
        if let Some(err) = err
            && let Some(status) = &mut view.status_line
        {
            let banner = if is_poll_err {
                let retry_lbl =
                    format_retry_interval(remote_poll_interval(self.consecutive_poll_failures));
                let stale_secs = self.last_poll_at.elapsed().as_secs();
                scrub_player_alert_jargon(&format!(
                    "▼ REFUSED [{}] (poll stalled — retrying in {retry_lbl}; last sync {stale_secs}s ago): {}",
                    err.code, err.message
                ))
            } else {
                scrub_player_alert_jargon(&format!("▼ REFUSED [{}]: {}", err.code, err.message))
            };
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                banner,
                ViewStyle::plain().with_fg(ViewColor::Red).bold(),
            )]));
        }
    }

    fn effective_end_of_season(&self, eos: &EndOfSeasonData) -> EndOfSeasonData {
        let mut out = eos.clone();
        if self.replay_exported {
            out.export_state = ReplayExportState::Exported;
        } else if self.replay_export_error.is_some() {
            out.export_state = ReplayExportState::Failed;
        }
        if self.transcript_exported {
            out.transcript_export_state = TranscriptExportState::Exported;
        } else if self.transcript_export_error.is_some() {
            out.transcript_export_state = TranscriptExportState::Failed;
        }
        out
    }

    pub(crate) fn build_current_view(
        &self,
        viewport: ViewportSize,
    ) -> Result<SeatScreenView, EngineError> {
        if let Some(ref eos) = self.snapshot.end_of_season {
            let eos_eff = self.effective_end_of_season(eos);
            let mut view = league_seat_ui::render_end_of_season_screen(
                &eos_eff,
                &self.eos_ui_state,
                self.snapshot.commodities.as_ref(),
                viewport,
            );
            if self.eos_ui_state.active_tab() == EndOfSeasonTab::ReplayExport
                && let Some(panel) = view.zones.first_mut().map(|z| &mut z.panel)
            {
                let replay_path = self.default_replay_path();
                push_wrapped_plain_rows(
                    &mut panel.rows,
                    "Replay path",
                    &scrub_secret_text(&replay_path.display().to_string()),
                    74,
                );
                if !self.replay_exported
                    && let Some(rp_err) = &self.replay_export_error
                {
                    push_wrapped_export_error_rows(&mut panel.rows, "Export error", rp_err);
                }
                if self.transcript_exported {
                    let tx_path = self.default_transcript_path();
                    push_wrapped_plain_rows(
                        &mut panel.rows,
                        "Transcript path",
                        &scrub_secret_text(&tx_path.display().to_string()),
                        74,
                    );
                } else if let Some(tx_err) = &self.transcript_export_error {
                    let tx_path = self.default_transcript_path();
                    push_wrapped_plain_rows(
                        &mut panel.rows,
                        "Transcript path",
                        &scrub_secret_text(&tx_path.display().to_string()),
                        74,
                    );
                    push_wrapped_export_error_rows(&mut panel.rows, "Export error", tx_err);
                }
                sync_panel_scroll_total(panel);
            }
            let eos_err = self
                .last_error
                .as_ref()
                .or(self.replay_export_error.as_ref())
                .or(self.transcript_export_error.as_ref());
            if eos_err.is_some() {
                self.attach_session_alert(
                    &mut view,
                    eos_err,
                    self.poll_alert_active && self.last_error.is_some(),
                );
            } else if self.is_poll_recovered_active()
                && let Some(status) = &mut view.status_line
            {
                status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    "▲ Reconnected — live table state synced".to_owned(),
                    ViewStyle::plain().with_fg(ViewColor::Green).bold(),
                )]));
            }
            return Ok(league_seat_ui::apply_accessibility(
                view,
                self.no_color || self.screen_reader,
                false,
            ));
        }

        if let Some(ref env) = self.snapshot.observation {
            let obs = ClubHost::observe_remote_seat(env)?;
            let mut view = league_seat_ui::render_turn_screen(
                &obs,
                &self.seat_state,
                PassKind::SubPassB,
                self.snapshot.commodities.as_ref(),
                viewport,
            );
            if self.last_error.is_some() {
                self.attach_session_alert(
                    &mut view,
                    self.last_error.as_ref(),
                    self.poll_alert_active,
                );
            } else if self.snapshot.seat_submitted_this_turn
                && let Some(status) = &mut view.status_line
            {
                let seat_count = obs.spec.seat_count;
                let ready = self.snapshot.submitted_seat_count;
                let prefix = if self.is_poll_recovered_active() {
                    "= Reconnected — "
                } else {
                    "= "
                };
                let notes_suffix = if self.active_resume_notice().is_some() {
                    " | vault notes restored"
                } else {
                    ""
                };
                status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    format!(
                        "{prefix}Turn bundle submitted — waiting for sweep ({ready}/{seat_count} seats ready){notes_suffix}"
                    ),
                    ViewStyle::plain().with_fg(ViewColor::Cyan).bold(),
                )]));
            } else if self.is_poll_recovered_active()
                && let Some(status) = &mut view.status_line
            {
                status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    "▲ Reconnected — live table state synced".to_owned(),
                    ViewStyle::plain().with_fg(ViewColor::Green).bold(),
                )]));
            } else if let Some(notice) = self.active_resume_notice()
                && let Some(status) = &mut view.status_line
            {
                status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    notice.to_owned(),
                    ViewStyle::plain().with_fg(ViewColor::Green).bold(),
                )]));
            }
            return Ok(league_seat_ui::apply_accessibility(
                view,
                self.no_color || self.screen_reader,
                false,
            ));
        }

        let mut view = league_seat_ui::neutral_session_view(
            self.snapshot.table_id,
            Turn(self.current_turn()),
            TurnPhase::AwaitingMandateReveal,
            PassKind::SubPassB,
            self.quit_requested,
            false,
            viewport,
        );
        if self.last_error.is_some() {
            self.attach_session_alert(&mut view, self.last_error.as_ref(), self.poll_alert_active);
        } else if self.is_poll_recovered_active()
            && let Some(status) = &mut view.status_line
        {
            status.alert = Some(ViewRow::from_spans(vec![ViewSpan::styled(
                "▲ Reconnected — live table state synced".to_owned(),
                ViewStyle::plain().with_fg(ViewColor::Green).bold(),
            )]));
        }
        Ok(league_seat_ui::apply_accessibility(
            view,
            self.no_color,
            self.screen_reader,
        ))
    }

    pub(crate) fn render_current_frame(&self, frame: &mut Frame<'_>) -> Result<(), EngineError> {
        let vp = ViewportSize::new(frame.area().width, frame.area().height);
        let view = self.build_current_view(vp)?;
        draw_screen_view(frame, &view);
        Ok(())
    }

    fn default_replay_path(&self) -> PathBuf {
        self.save_dir
            .join(format!("game-{}.replay.json", self.snapshot.table_id.0))
    }

    fn default_transcript_path(&self) -> PathBuf {
        self.export_transcript_path.clone().unwrap_or_else(|| {
            self.save_dir.join(format!(
                "game-{}-seat-{}.transcript.json",
                self.snapshot.table_id.0, self.seat
            ))
        })
    }

    pub(crate) fn persist_resume_state(&mut self) -> Result<(), StructuredError> {
        if self.snapshot.end_of_season.is_some() {
            return Ok(());
        }
        let Some(ref env) = self.snapshot.observation else {
            return Ok(());
        };
        let seen_swept = if self.seat_state.resume_digest_open() || self.post_submit_turn_unseen {
            self.last_persisted_swept_turns
        } else {
            u8::try_from(env.public_receipts.len()).unwrap_or(u8::MAX)
        };
        save_remote_resume_state(
            &self.save_dir,
            self.snapshot.table_id,
            self.seat,
            seen_swept,
            self.seat_state.notes_draft(),
        )
        .map_err(|e| e.to_structured_error())?;
        self.last_persisted_swept_turns = seen_swept;
        Ok(())
    }

    fn submit_turn(&mut self) -> Result<(), StructuredError> {
        let Some(ref env) = self.snapshot.observation else {
            return Err(host_error(
                "INVALID_PHASE",
                "cannot submit turn outside TalkAndMarket phase",
                None,
            ));
        };
        let turn = env.preview.turn;
        let seen_swept = u8::try_from(env.public_receipts.len()).unwrap_or(u8::MAX);
        self.post_submit_turn_unseen = false;
        save_remote_resume_state(
            &self.save_dir,
            self.snapshot.table_id,
            self.seat,
            seen_swept,
            self.seat_state.notes_draft(),
        )
        .map_err(|e| e.to_structured_error())?;
        self.last_persisted_swept_turns = seen_swept;

        let snap = self
            .client
            .submit_turn_bundle(
                &mut self.keystore,
                self.snapshot.table_id,
                turn,
                self.seat,
                self.staged_bundle.clone(),
            )
            .map_err(|e| e.to_structured_error())?;
        self.sync_from_snapshot(snap);
        if self
            .snapshot
            .observation
            .as_ref()
            .is_some_and(|e| e.public_receipts.len() > usize::from(seen_swept))
        {
            self.post_submit_turn_unseen = true;
        }
        Ok(())
    }

    fn remote_replay_export_error(raw: StructuredError) -> StructuredError {
        StructuredError::new(
            "TUI_REPLAY_EXPORT_FAILED",
            scrub_secret_text(&format!(
                "Season finalized cleanly, but replay export failed: {}",
                raw.message
            )),
            "Check `--save-dir` directory permissions and path, then retry replay export (`e` / `Enter`).",
            raw.retryable,
        )
        .with_cause(raw.code)
    }

    fn export_replay(&mut self) -> Result<PathBuf, StructuredError> {
        let Some(ref eos) = self.snapshot.end_of_season else {
            return Err(host_error(
                "INVALID_PHASE",
                "refused ExportReplay outside Completed phase",
                None,
            ));
        };
        let bytes = self
            .client
            .fetch_replay_bytes()
            .map_err(|e| Self::remote_replay_export_error(e.to_structured_error()))?;
        let parsed = SeasonReplayLog::from_json_slice(&bytes)
            .map_err(|err| Self::remote_replay_export_error(scrub_engine_error(&err)))?;
        let outcome = replay_season(&parsed)
            .map_err(|err| Self::remote_replay_export_error(scrub_engine_error(&err)))?;
        if outcome.scoreboard != eos.scoreboard {
            return Err(Self::remote_replay_export_error(host_error(
                "REPLAY_SCOREBOARD_DIVERGENCE",
                "offline replay verification scoreboard differed from server scoreboard",
                None,
            )));
        }
        let replay_path = self.default_replay_path();
        write_atomic_bytes(&replay_path, &bytes)
            .map_err(|e| Self::remote_replay_export_error(e.to_structured_error()))?;
        self.replay_exported = true;
        self.replay_export_error = None;
        Ok(replay_path)
    }

    fn transcript_export_error(raw: StructuredError) -> StructuredError {
        StructuredError::new(
            "TUI_TRANSCRIPT_EXPORT_FAILED",
            scrub_secret_text(&format!(
                "Season finalized cleanly, but transcript export failed: {}",
                raw.message
            )),
            "Check `--save-dir` / `--export-transcript` directory permissions and path, then retry.",
            raw.retryable,
        )
        .with_cause(raw.code)
    }

    fn export_transcript(
        &mut self,
        override_path: Option<&Path>,
    ) -> Result<PathBuf, StructuredError> {
        if self.snapshot.end_of_season.is_none() {
            return Err(host_error(
                "INVALID_PHASE",
                "refused ExportTranscript outside Completed phase",
                None,
            ));
        }
        let src = self
            .client
            .fetch_transcript_source(&mut self.keystore, self.snapshot.table_id, self.seat)
            .map_err(|e| Self::transcript_export_error(e.to_structured_error()))?;
        let turn = self.current_turn().max(1);
        let bundle =
            build_scrubbed_transcript_bundle(&src, Some((turn, self.seat_state.notes_draft())));
        let path = override_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.default_transcript_path());
        write_scrubbed_transcript_file(&path, &bundle)
            .map_err(|e| Self::transcript_export_error(e.to_structured_error()))?;
        self.transcript_exported = true;
        Ok(path)
    }

    pub(crate) fn handle_key_event(
        &mut self,
        key: SeatKeyEvent,
        viewport: ViewportSize,
    ) -> Result<(), StructuredError> {
        if !self.poll_alert_active {
            self.last_error = None;
        }
        if let Some(eos) = self.snapshot.end_of_season.clone() {
            let eos_eff = self.effective_end_of_season(&eos);
            let step = league_seat_ui::handle_end_of_season_key(
                &eos_eff,
                self.eos_ui_state.clone(),
                self.snapshot.commodities.as_ref(),
                viewport,
                key,
            );
            self.eos_ui_state = step.state;
            if let Some(intent) = step.intent {
                match intent.kind {
                    SeatIntentKind::ExportReplay => match self.export_replay() {
                        Ok(_) => {
                            self.replay_export_error = None;
                        }
                        Err(err) => {
                            self.last_error = Some(err.clone());
                            self.replay_export_error = Some(err.clone());
                            return Err(err);
                        }
                    },
                    SeatIntentKind::ExportTranscript => match self.export_transcript(None) {
                        Ok(_) => {
                            self.transcript_export_error = None;
                        }
                        Err(err) => {
                            self.last_error = Some(err.clone());
                            self.transcript_export_error = Some(err.clone());
                            return Err(err);
                        }
                    },
                    SeatIntentKind::Quit => {
                        self.quit_requested = true;
                    }
                    _ => {}
                }
            }
            return Ok(());
        }

        let Some(ref env) = self.snapshot.observation else {
            if !key.is_repeat
                && (matches!(key.code, SeatKeyCode::Char('q') | SeatKeyCode::Esc)
                    || (key.code == SeatKeyCode::Char('c') && key.modifiers.ctrl))
            {
                self.quit_requested = true;
            }
            return Ok(());
        };
        let obs = ClubHost::observe_remote_seat(env).map_err(|err| scrub_engine_error(&err))?;
        let prev_notes_edit = self.seat_state.notes_edit_active();
        let prev_digest_open = self.seat_state.resume_digest_open();
        let step = league_seat_ui::handle_seat_key(
            &obs,
            self.seat_state.clone(),
            PassKind::SubPassB,
            self.snapshot.commodities.as_ref(),
            viewport,
            key,
        );
        self.seat_state = step.state;
        if step
            .intent
            .as_ref()
            .is_none_or(|i| i.kind != SeatIntentKind::Quit)
        {
            self.post_submit_turn_unseen = false;
        }
        let notes_finished = prev_notes_edit && !self.seat_state.notes_edit_active();
        let digest_toggled = prev_digest_open != self.seat_state.resume_digest_open();
        if (notes_finished || digest_toggled)
            && let Err(err) = self.persist_resume_state()
        {
            self.last_error = Some(err.clone());
            return Err(err);
        }
        if let Some(intent) = step.intent
            && let Err(err) = self.apply_remote_intent(&obs, intent)
        {
            self.last_error = Some(err.clone());
            return Err(err);
        }
        Ok(())
    }

    fn apply_remote_intent(
        &mut self,
        obs: &SeatObservation,
        intent: SeatIntent,
    ) -> Result<(), StructuredError> {
        match intent.kind {
            SeatIntentKind::SubmitMarketAction => {
                let action = intent.market_action.ok_or_else(|| {
                    host_error("MISSING_MARKET_ACTION", "missing market_action", None)
                })?;
                if action.actor_seat() != self.seat {
                    return Err(host_error(
                        "SEAT_MISMATCH",
                        "refused MarketAction for another seat",
                        None,
                    ));
                }
                self.market_seq = self.market_seq.saturating_add(1);
                let snap = self
                    .client
                    .submit_market_action(
                        &mut self.keystore,
                        self.snapshot.table_id,
                        obs.turn,
                        self.seat,
                        self.market_seq,
                        action,
                    )
                    .map_err(|e| e.to_structured_error())?;
                self.sync_from_snapshot(snap);
                Ok(())
            }
            SeatIntentKind::UpdateBundle => {
                let op = intent.bundle_action.ok_or_else(|| {
                    host_error("MISSING_BUNDLE_ACTION", "missing bundle_action", None)
                })?;
                let mut candidate = self.staged_bundle.clone();
                op.apply_to(&mut candidate);
                let _ = preview_seat_bundle(
                    &obs.to_public_preview_state(),
                    &AiPreviewRequest {
                        seat: self.seat,
                        market_actions: Vec::new(),
                        bundle: candidate.clone(),
                    },
                )
                .map_err(|err| scrub_engine_error(&err))?;
                self.staged_bundle = candidate.clone();
                self.seat_state.set_staged_bundle(candidate);
                Ok(())
            }
            SeatIntentKind::RequestWhatIf => {
                let req = intent.what_if.ok_or_else(|| {
                    host_error("MISSING_WHAT_IF_REQUEST", "missing what_if", None)
                })?;
                let mut preview = preview_what_if(&obs.to_public_preview_state(), &req)
                    .map_err(|err| scrub_engine_error(&err))?;
                for refused in &mut preview.refused_market_actions {
                    refused.message = scrub_secret_text(&refused.message);
                }
                self.seat_state.set_what_if_preview(Some(preview));
                Ok(())
            }
            SeatIntentKind::OpenChronicleModal => {
                self.seat_state.set_chronicle_open(true);
                Ok(())
            }
            SeatIntentKind::CloseChronicleModal => {
                self.seat_state.set_chronicle_open(false);
                Ok(())
            }
            SeatIntentKind::OpenLedgerDrawer => {
                self.seat_state.set_ledger_drawer_open(true);
                Ok(())
            }
            SeatIntentKind::CloseLedgerDrawer => {
                self.seat_state.set_ledger_drawer_open(false);
                Ok(())
            }
            SeatIntentKind::OpenHelpModal => {
                self.seat_state.set_help_open(true);
                Ok(())
            }
            SeatIntentKind::CloseHelpModal => {
                self.seat_state.set_help_open(false);
                Ok(())
            }
            SeatIntentKind::SendWhisper => {
                let payload = intent.whisper.ok_or_else(|| {
                    host_error("MISSING_WHISPER_PAYLOAD", "missing whisper payload", None)
                })?;
                if let Err(err) = payload.header.validate(obs.spec.seat_count) {
                    let msg = scrub_player_alert_jargon(&format!("Invalid whisper header: {err}"));
                    self.set_whisper_status(WhisperDeskStatus {
                        is_error: true,
                        message: msg,
                    });
                    let _ = self.refresh_state();
                    return Ok(());
                }
                let word_count = match check_whisper_word_limit(&payload.header, &payload.body) {
                    Ok(w) => w,
                    Err(refusal) => {
                        self.whisper_events
                            .push(format!("refused_pre_send: {refusal}"));
                        self.set_whisper_status(WhisperDeskStatus {
                            is_error: true,
                            message: scrub_player_alert_jargon(&refusal),
                        });
                        let _ = self.refresh_state();
                        return Ok(());
                    }
                };
                if let Err(tui_err) = self.refresh_state() {
                    let structured = tui_err.to_structured_error();
                    let msg = scrub_player_alert_jargon(&format!(
                        "Cannot send whisper while remote table is unavailable [{}]: {}",
                        structured.code, structured.message
                    ));
                    self.whisper_events.push(format!("send_aborted: {msg}"));
                    self.set_whisper_status(WhisperDeskStatus {
                        is_error: true,
                        message: msg,
                    });
                    return Err(structured);
                }
                let Some(active_turn) = self.active_talk_turn() else {
                    let msg =
                        "Cannot send whisper: remote table is no longer in TalkAndMarket phase."
                            .to_owned();
                    self.whisper_events.push(format!("send_aborted: {msg}"));
                    self.set_whisper_status(WhisperDeskStatus {
                        is_error: true,
                        message: msg.clone(),
                    });
                    return Err(host_error("INVALID_PHASE", &msg, None));
                };
                let pair = (self.seat, payload.recipient_seat);
                let seq = self
                    .whisper_next_seq
                    .get(&pair)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                let unsigned = UnsignedWhisperEnvelope {
                    table_id: self.snapshot.table_id,
                    turn: active_turn,
                    sub_round: self.snapshot.whisper_inbox.current_sub_round.max(1),
                    sender_seat: self.seat,
                    recipient_seat: payload.recipient_seat,
                    envelope_seq: seq,
                    header: payload.header,
                    untrusted_body: payload.body,
                };
                let signed = self
                    .keystore
                    .sign_whisper(&unsigned)
                    .map_err(|e| e.to_structured_error())?;
                match self.client.submit_whisper(&signed) {
                    Ok(()) => {
                        self.whisper_next_seq.insert(pair, seq);
                        self.seat_state.clear_whisper_draft();
                        let notice = format!(
                            "Sent signed whisper #{seq} ({word_count} words) to S{}.",
                            payload.recipient_seat
                        );
                        self.whisper_events.push(notice.clone());
                        self.set_whisper_status(WhisperDeskStatus {
                            is_error: false,
                            message: notice,
                        });
                    }
                    Err(e) => {
                        let msg = scrub_player_alert_jargon(&e.to_string());
                        self.whisper_events.push(format!("relay_rejected: {msg}"));
                        self.set_whisper_status(WhisperDeskStatus {
                            is_error: true,
                            message: msg,
                        });
                    }
                }
                let _ = self.refresh_state();
                Ok(())
            }
            SeatIntentKind::ReleaseWhisperTick => {
                if let Err(tui_err) = self.refresh_state() {
                    let structured = tui_err.to_structured_error();
                    let msg = scrub_player_alert_jargon(&format!(
                        "Whisper inbox refresh failed [{}]: {}",
                        structured.code, structured.message
                    ));
                    self.whisper_events.push(format!("refresh_failed: {msg}"));
                    self.set_whisper_status(WhisperDeskStatus {
                        is_error: true,
                        message: msg,
                    });
                    return Err(structured);
                }
                let notice = "Whisper ticks advance automatically on Steward validated ledger milestones; refreshing inbox.".to_owned();
                self.whisper_events.push(notice.clone());
                self.set_whisper_status(WhisperDeskStatus {
                    is_error: false,
                    message: notice,
                });
                Ok(())
            }
            SeatIntentKind::LockAndHandOff => self.submit_turn(),
            SeatIntentKind::Quit => {
                if let Err(err) = self.persist_resume_state() {
                    self.last_error = Some(err);
                }
                self.quit_requested = true;
                Ok(())
            }
            SeatIntentKind::SubmitMandateReveal
            | SeatIntentKind::ExportReplay
            | SeatIntentKind::ExportTranscript => Err(host_error(
                "INVALID_PHASE",
                "only valid after season close",
                None,
            )),
        }
    }
}

fn select_legal_remote_human_bundle(obs: &SeatObservation) -> SealedOrderBundle {
    let idx = usize::from(obs.seat);
    let mut candidate = SealedOrderBundle::default();
    if let Some(seat_cfg) = obs.spec.seats.get(idx)
        && let Some(seat_state) = obs.seats.get(idx)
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
        for proj in &obs.spec.projects {
            let can_fund = proj.inputs.iter().all(|&(good_idx, amt)| {
                good_idx == obs.seat
                    && seat_state
                        .refined
                        .get(usize::from(good_idx))
                        .copied()
                        .unwrap_or(0)
                        >= amt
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
        &obs.to_public_preview_state(),
        &AiPreviewRequest {
            seat: obs.seat,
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

/// Runs a deterministic scripted `--join` session against a live `StewardLoopbackServer`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_remote_scripted_session(
    join_url: &str,
    allow_loopback_http: bool,
    seat: u8,
    save_dir: &Path,
    preset: Option<TurnPacePreset>,
    export_transcript: bool,
    export_transcript_path: Option<&Path>,
    script_path: &Path,
    frames_out_path: Option<&Path>,
    no_color: bool,
    screen_reader: bool,
    diag_sink: &mut TuiDiagnosticSink,
) -> Result<(), TuiError> {
    let mut session = RemoteTuiSession::connect(
        join_url,
        allow_loopback_http,
        seat,
        save_dir,
        preset,
        export_transcript,
        export_transcript_path.map(Path::to_path_buf),
        no_color,
        screen_reader,
    )?;
    let spec = load_tui_script_file(script_path)
        .map_err(|e| TuiError::InvalidUsage(scrub_tui_diagnostic_text(&e.to_string())))?;

    let mut terminal = create_terminal(TestBackend::new(120, 40))?;
    let vp = ViewportSize::new(120, 40);
    let mut frames = Vec::new();
    let table_id = session.snapshot.table_id.0;

    diag_sink.emit(
        LogLevel::Normal,
        &format!(
            "remote scripted session started ({})",
            session.metadata_summary()
        ),
    );

    let mut last_submitted_turn: Option<u8> = None;
    for step in &spec.steps {
        match step {
            TuiScriptOp::Key { key } => {
                let ev = parse_script_key_event(key)?;
                session
                    .handle_key_event(ev, vp)
                    .map_err(TuiError::SessionHalted)?;
            }
            TuiScriptOp::TypeText { text } => {
                for ch in text.chars() {
                    session
                        .handle_key_event(
                            SeatKeyEvent {
                                code: SeatKeyCode::Char(ch),
                                modifiers: SeatKeyModifiers::NONE,
                                is_repeat: false,
                            },
                            vp,
                        )
                        .map_err(TuiError::SessionHalted)?;
                }
            }
            TuiScriptOp::PollInbox => {
                session.refresh_state()?;
            }
            TuiScriptOp::Capture { tag } => {
                session.refresh_state()?;
                let mut draw_err: Option<String> = None;
                let draw_res = terminal.draw(|f| {
                    if let Err(err) = session.render_current_frame(f) {
                        draw_err = Some(scrub_tui_diagnostic_text(&err.to_string()));
                    }
                });
                if draw_res.is_err() {
                    return Err(TuiError::TerminalIo(
                        "headless TestBackend draw error".to_owned(),
                    ));
                }
                if let Some(msg) = draw_err {
                    return Err(TuiError::TerminalIo(msg));
                }
                frames.push(league_relay::CapturedFrameRecord {
                    tag: tag.clone(),
                    no_color,
                    screen_reader,
                    text: test_backend_buffer_text(&terminal),
                });
                if !session.seat_state.resume_digest_open() {
                    session.post_submit_turn_unseen = false;
                }
            }
            TuiScriptOp::SubmitTurn => {
                let submitted_turn = session.current_turn();
                session.submit_turn().map_err(TuiError::SessionHalted)?;
                last_submitted_turn = Some(submitted_turn);
            }
            TuiScriptOp::WaitTurnAdvance { timeout_ms } => {
                let start_turn = last_submitted_turn
                    .take()
                    .unwrap_or_else(|| session.current_turn());
                if session.is_completed() || session.current_turn() != start_turn {
                    continue;
                }
                let deadline =
                    std::time::Instant::now() + Duration::from_millis((*timeout_ms).max(50));
                loop {
                    session.refresh_state()?;
                    if session.is_completed() || session.current_turn() != start_turn {
                        break;
                    }
                    if std::time::Instant::now() > deadline {
                        return Err(TuiError::SessionHalted(host_error(
                            "TURN_ADVANCE_TIMEOUT",
                            &format!("timed out waiting for turn {start_turn} to advance"),
                            None,
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            TuiScriptOp::AutoPlayRemoteSeason {
                skip_turns,
                disconnect_after_submit_turn,
                timeout_ms,
            } => {
                last_submitted_turn = None;
                let deadline =
                    std::time::Instant::now() + Duration::from_millis((*timeout_ms).max(1_000));
                let mut skipped_seen: Option<u8> = None;
                while std::time::Instant::now() <= deadline {
                    session.refresh_state()?;
                    if session.is_completed() {
                        break;
                    }
                    if let Some(turn) = session.active_talk_turn() {
                        if let Some(skip_t) = skipped_seen
                            && turn == skip_t
                        {
                            std::thread::sleep(Duration::from_millis(15));
                            continue;
                        }
                        if skip_turns.contains(&turn) {
                            skipped_seen = Some(turn);
                            let _ = save_remote_resume_state(
                                &session.save_dir,
                                session.snapshot.table_id,
                                session.seat,
                                u8::try_from(
                                    session
                                        .snapshot
                                        .observation
                                        .as_ref()
                                        .map_or(0, |o| o.public_receipts.len()),
                                )
                                .unwrap_or(u8::MAX),
                                session.seat_state.notes_draft(),
                            );
                            std::thread::sleep(Duration::from_millis(15));
                            continue;
                        }
                        skipped_seen = None;
                        if !session.seat_submitted_this_turn() {
                            if let Some(ref env) = session.snapshot.observation {
                                let obs = ClubHost::observe_remote_seat(env)
                                    .map_err(|e| TuiError::SessionHalted(scrub_engine_error(&e)))?;
                                session.staged_bundle = select_legal_remote_human_bundle(&obs);
                            }
                            session.submit_turn().map_err(TuiError::SessionHalted)?;
                            if *disconnect_after_submit_turn == Some(turn) {
                                session.quit_requested = true;
                                break;
                            }
                            continue;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                if !session.is_completed() && !session.quit_requested {
                    return Err(TuiError::SessionHalted(host_error(
                        "AUTO_PLAY_TIMEOUT",
                        "timed out waiting for remote season close",
                        None,
                    )));
                }
            }
        }
    }

    let _ = session.persist_resume_state();
    if export_transcript && session.is_completed() && !session.transcript_exported {
        session
            .export_transcript(export_transcript_path)
            .map_err(TuiError::SessionHalted)?;
    }

    let report = TuiScriptReport {
        seat,
        table_id,
        pubkey_hex: session.pubkey_hex.clone(),
        keystore_dir: session.keystore.dir().display().to_string(),
        frames,
        whisper_events: session.whisper_events.clone(),
    };
    if let Some(out_path) = frames_out_path {
        write_tui_script_report(out_path, &report)
            .map_err(|e| TuiError::TerminalIo(scrub_tui_diagnostic_text(&e.to_string())))?;
    }
    diag_sink.emit(
        LogLevel::Normal,
        &format!(
            "remote scripted session finished ({})",
            session.metadata_summary()
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use league_core::{
        CharterBidOrder, CharterRole, ConverterRunOrder, CouncilVoteBallot, HumanWhatIfRequest,
        MandateKind, OfferProposal, OfferSide, PreviewTieMode, TableMode,
        deal_graded_mandates_with_entropy, replay_season_with_state_predicates,
    };
    use league_gen::{
        GeneratorConfig, SeatCount, SeedPool, TablePurpose, TableSetupOptions,
        generate_ring_table_for_setup, is_reserved_test_seed,
        ring_table_to_table_spec_with_explicit_entropy, seed_pool,
    };
    use league_seat_types::{
        AssetId, BundleDraftAction, COMMODITY_DISPLAY_CATALOG, HYPOTHETICAL_CLOSE_MARK_CAVEAT,
        RefusedActionPreview, SeatConfig, SeatKeyCode, SeatKeyEvent, SeatKeyModifiers,
        SeatSpoilagePreview, SeatUpkeepPreview, Step0To7SweepSummary, ViewAxis, ViewLabel,
        ViewLayoutMode, ViewModal, ViewRow, ViewScroll, ViewSizeHint, ViewSpan, ViewStatusLine,
        ViewTabBar, ViewTabItem, ViewTableCell, ViewTableColumn, ViewZoneGroup, ViewZoneId,
        ViewZonePanel, ViewZoneSpec, WhatIfPreview, format_numeraire_display,
    };
    use league_seat_ui::CenterTab;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::collections::BTreeSet;

    fn dev_ring_table_for_seats(start_seed: u64, seat_count: SeatCount) -> RingTable {
        let cfg = GeneratorConfig {
            seat_count: Some(seat_count),
            ..GeneratorConfig::default()
        };
        let opts = TableSetupOptions {
            purpose: TablePurpose::Dev,
            training_logged: false,
        };
        for seed in start_seed..1_000 {
            if is_reserved_test_seed(seed) || seed_pool(seed) != SeedPool::Dev {
                continue;
            }
            if let Ok((checked, _, _)) = generate_ring_table_for_setup(seed, opts, &cfg)
                && let Some(table) = checked.into_clear_table()
            {
                return table;
            }
        }
        panic!("no feasible dev table found from seed {start_seed}");
    }

    fn dev_ring_table(start_seed: u64) -> RingTable {
        dev_ring_table_for_seats(start_seed, SeatCount::Four)
    }

    fn distinct_mandate_deal_seed(ring: &RingTable, human_seats: &[u8]) -> [u8; 32] {
        let salts: Vec<RevealSalt> = (0..ring.seat_count.as_u8())
            .map(|i| RevealSalt([0x41_u8.wrapping_add(i); 32]))
            .collect();
        for seed_byte in 1_u8..=255 {
            let eval_seed = must_ok(SealedEvalSeed::try_from_bytes([0x77; 32]), "eval seed");
            let deal_seed = [seed_byte; 32];
            let (spec, _cmap, deal, _eval) = must_ok(
                ring_table_to_table_spec_with_explicit_entropy(
                    ring,
                    TableId(91_000),
                    human_seats,
                    deal_seed,
                    &salts,
                    eval_seed,
                ),
                "bridge",
            );
            let mut fulls = BTreeSet::new();
            let mut clips = BTreeSet::new();
            for rev in &deal.seat_reveals {
                let s = mandate_short_marker(rev.mandate.kind);
                clips.insert(s.chars().take(22).collect::<String>());
                fulls.insert(s);
            }
            let n = usize::from(spec.seat_count);
            if fulls.len() == n && clips.len() == n {
                return deal_seed;
            }
        }
        panic!("could not find pairwise-distinct mandate deal within 255 seeds");
    }

    fn build_explicit_sessions(
        ring: &RingTable,
        table_id: TableId,
        human_seats: &[u8],
        deal_seed: [u8; 32],
        eval_seed_bytes: [u8; 32],
        bot_tie_seed: u64,
    ) -> (TuiHostSession, ClubHost, CommodityDisplayMap) {
        let salts: Vec<RevealSalt> = (0..ring.seat_count.as_u8())
            .map(|i| RevealSalt([0x41_u8.wrapping_add(i); 32]))
            .collect();
        let eval_1 = must_ok(SealedEvalSeed::try_from_bytes(eval_seed_bytes), "eval_1");
        let eval_2 = must_ok(SealedEvalSeed::try_from_bytes(eval_seed_bytes), "eval_2");
        let (spec, cmap, deal, eval_1) = must_ok(
            ring_table_to_table_spec_with_explicit_entropy(
                ring,
                table_id,
                human_seats,
                deal_seed,
                &salts,
                eval_1,
            ),
            "bridge 1",
        );
        let dmap = cmap.to_display_map();
        let tui = must_ok(
            TuiHostSession::from_explicit_setup(
                spec.clone(),
                ring.seed,
                Some(dmap.clone()),
                deal.clone(),
                eval_1,
                bot_tie_seed,
            ),
            "tui setup",
        );
        let headless = must_ok(
            ClubHost::new(spec, ring.seed, deal, eval_2, bot_tie_seed),
            "headless setup",
        );
        (tui, headless, dmap)
    }

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn find_text_coords(terminal: &Terminal<TestBackend>, needle: &str) -> Option<(u16, u16)> {
        let txt = screen_text(terminal);
        for (y, line) in txt.lines().enumerate() {
            if let Some(byte_idx) = line.find(needle) {
                let x = line[..byte_idx].chars().count();
                return Some((u16::try_from(x).unwrap_or(0), u16::try_from(y).unwrap_or(0)));
            }
        }
        None
    }

    fn key(ch: char) -> SeatKeyEvent {
        SeatKeyEvent::new(SeatKeyCode::Char(ch), SeatKeyModifiers::NONE)
    }

    fn key_code(code: SeatKeyCode) -> SeatKeyEvent {
        SeatKeyEvent::new(code, SeatKeyModifiers::NONE)
    }

    fn ctrl_key(ch: char) -> SeatKeyEvent {
        SeatKeyEvent::new(SeatKeyCode::Char(ch), SeatKeyModifiers::CTRL)
    }

    fn type_text_in_mode(
        session: &mut TuiHostSession,
        mode_key: char,
        text: &str,
        vp: ViewportSize,
    ) {
        must_ok(
            session.handle_key_event(key(mode_key), vp),
            "enter edit mode",
        );
        for ch in text.chars() {
            must_ok(session.handle_key_event(key(ch), vp), "type char");
        }
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "commit edit text",
        );
    }

    #[derive(Debug, Clone)]
    struct CapturedSeasonDraw {
        turn: u8,
        active_seat: Option<u8>,
        view_text: String,
        buffer_text: String,
    }

    #[derive(Debug, Clone)]
    struct MandateLeakSpec {
        short_full: String,
        clipped_drawer: String,
        debug_kind: String,
        bonus_line: String,
        target_tokens: Vec<String>,
    }

    fn build_mandate_leak_spec(mandate: &league_core::PrivateMandate) -> MandateLeakSpec {
        let short_full = mandate_short_marker(mandate.kind);
        let clipped_drawer: String = short_full.chars().take(22).collect();
        let debug_kind = format!("{:?}", mandate.kind);
        let bonus_line = format!("Bonus: +{} eq", mandate.bonus_equity);
        let target_tokens = match mandate.kind {
            MandateKind::MinProjectEquity { target } => {
                let full_t = format!(">={target}");
                let clipped_t: String = full_t.chars().take(5).collect();
                vec![full_t, clipped_t]
            }
            MandateKind::MinRefinedVariety {
                distinct_goods,
                min_each,
            } => vec![format!("{distinct_goods}x{min_each}")],
            MandateKind::MaintainCleanCredit { min_tier } => {
                vec![format!("CleanCredit >= {min_tier:?}")]
            }
            MandateKind::MinActivePartners { min_partners } => {
                vec![format!("ActivePartners >= {min_partners}")]
            }
        };
        MandateLeakSpec {
            short_full,
            clipped_drawer,
            debug_kind,
            bonus_line,
            target_tokens,
        }
    }

    fn draw_and_capture(
        session: &TuiHostSession,
        terminal: &mut Terminal<TestBackend>,
        vp: ViewportSize,
        turn: u8,
        active_seat: Option<u8>,
        frames: &mut Vec<CapturedSeasonDraw>,
    ) {
        let view = must_ok(session.build_current_view(vp), "build current view");
        let view_text = view.plain_text();
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &view)),
            "draw captured view",
        );
        frames.push(CapturedSeasonDraw {
            turn,
            active_seat,
            view_text,
            buffer_text: screen_text(terminal),
        });
    }

    fn unlock_curtain_and_capture(
        session: &mut TuiHostSession,
        terminal: &mut Terminal<TestBackend>,
        vp: ViewportSize,
        frames: &mut Vec<CapturedSeasonDraw>,
    ) {
        if !session.is_curtain_open() {
            return;
        }
        draw_and_capture(session, terminal, vp, session.turn(), None, frames);
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space");
        draw_and_capture(session, terminal, vp, session.turn(), None, frames);
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
    }

    fn check_season_leaks(
        frames: &[CapturedSeasonDraw],
        mandates: &[MandateLeakSpec],
        salt_hexes: &[String],
        digests: &[[u8; 32]],
        drawn_shock_bps_by_turn: &[(u8, u8, league_core::Bps)],
    ) -> Result<(), String> {
        if frames.is_empty() {
            return Err("expected at least one captured frame".to_owned());
        }
        let digest_hexes: Vec<(String, String)> = digests
            .iter()
            .map(|d| {
                let full: String = d.iter().map(|b| format!("{b:02x}")).collect();
                let short = full.chars().take(8).collect();
                (full, short)
            })
            .collect();
        let salt_prefixes: Vec<(String, String)> = salt_hexes
            .iter()
            .map(|s| {
                let low = s.to_ascii_lowercase();
                let short = low.chars().take(16).collect();
                (low, short)
            })
            .collect();

        for frame in frames {
            let v_low = frame.view_text.to_ascii_lowercase();
            let b_low = frame.buffer_text.to_ascii_lowercase();
            if frame.active_seat.is_none()
                && (frame.view_text.contains("Private Vault")
                    || frame.view_text.contains("Private Mandate")
                    || frame.buffer_text.contains("Private Vault")
                    || frame.buffer_text.contains("Private Mandate"))
            {
                return Err(format!(
                    "Turn {} non-active frame exposed Private Vault/Mandate",
                    frame.turn
                ));
            }
            let own = frame.active_seat.and_then(|s| mandates.get(usize::from(s)));
            for (seat_idx, spec) in mandates.iter().enumerate() {
                if frame
                    .active_seat
                    .is_some_and(|s| usize::from(s) == seat_idx)
                {
                    continue;
                }
                if own.is_none_or(|o| o.short_full != spec.short_full) {
                    if frame.view_text.contains(&spec.short_full) {
                        return Err(format!(
                            "Turn {} seat {:?} pre-draw view leaked seat {seat_idx}'s mandate `{}`",
                            frame.turn, frame.active_seat, spec.short_full
                        ));
                    }
                    if frame.buffer_text.contains(&spec.short_full) {
                        return Err(format!(
                            "Turn {} seat {:?} buffer leaked seat {seat_idx}'s mandate `{}`",
                            frame.turn, frame.active_seat, spec.short_full
                        ));
                    }
                }
                if own.is_none_or(|o| o.clipped_drawer != spec.clipped_drawer)
                    && frame.buffer_text.contains(&spec.clipped_drawer)
                {
                    return Err(format!(
                        "Turn {} seat {:?} buffer leaked seat {seat_idx}'s clipped mandate `{}`",
                        frame.turn, frame.active_seat, spec.clipped_drawer
                    ));
                }
                if own.is_none_or(|o| o.debug_kind != spec.debug_kind)
                    && (frame.view_text.contains(&spec.debug_kind)
                        || frame.buffer_text.contains(&spec.debug_kind))
                {
                    return Err(format!(
                        "Turn {} seat {:?} leaked seat {seat_idx}'s Debug mandate `{}`",
                        frame.turn, frame.active_seat, spec.debug_kind
                    ));
                }
                if own.is_none_or(|o| o.bonus_line != spec.bonus_line)
                    && (frame.view_text.contains(&spec.bonus_line)
                        || frame.buffer_text.contains(&spec.bonus_line))
                {
                    return Err(format!(
                        "Turn {} seat {:?} leaked seat {seat_idx}'s mandate bonus `{}`",
                        frame.turn, frame.active_seat, spec.bonus_line
                    ));
                }
                for tok in &spec.target_tokens {
                    if own.is_none_or(|o| !o.target_tokens.contains(tok))
                        && (frame.view_text.contains(tok) || frame.buffer_text.contains(tok))
                    {
                        return Err(format!(
                            "Turn {} seat {:?} leaked seat {seat_idx}'s mandate target `{tok}`",
                            frame.turn, frame.active_seat,
                        ));
                    }
                }
            }
            for (salt_full, salt_short) in &salt_prefixes {
                if v_low.contains(salt_full)
                    || b_low.contains(salt_full)
                    || (!salt_short.is_empty()
                        && (v_low.contains(salt_short) || b_low.contains(salt_short)))
                {
                    return Err(format!(
                        "Turn {} seat {:?} leaked mandate salt hex",
                        frame.turn, frame.active_seat
                    ));
                }
            }
            for (d_full, d_short) in &digest_hexes {
                if v_low.contains(d_full)
                    || b_low.contains(d_full)
                    || (!d_short.is_empty() && (v_low.contains(d_short) || b_low.contains(d_short)))
                {
                    return Err(format!(
                        "Turn {} seat {:?} leaked post_state_digest `{d_full}`",
                        frame.turn, frame.active_seat
                    ));
                }
            }
            for &(realize_turn, _forecast_turn, mag_bps) in drawn_shock_bps_by_turn {
                if frame.turn < realize_turn {
                    let tight = format!("{mag_bps}bps");
                    let spaced = format!("{mag_bps} bps");
                    let pct = format!("{:.2}%", f64::from(mag_bps) / 100.0);
                    let view_no_closing = frame
                        .view_text
                        .replace("35.00% roll each Sweep", "<closing_roll>");
                    let buf_no_closing = frame
                        .buffer_text
                        .replace("35.00% roll each Sweep", "<closing_roll>");
                    if frame.view_text.contains(&tight)
                        || frame.buffer_text.contains(&tight)
                        || frame.view_text.contains(&spaced)
                        || frame.buffer_text.contains(&spaced)
                    {
                        return Err(format!(
                            "Turn {} seat {:?} leaked unrealized shock magnitude `{tight}` (realizes T{realize_turn})",
                            frame.turn, frame.active_seat
                        ));
                    }
                    if view_no_closing.contains(&pct) || buf_no_closing.contains(&pct) {
                        return Err(format!(
                            "Turn {} seat {:?} leaked unrealized shock percentage `{pct}` (realizes T{realize_turn})",
                            frame.turn, frame.active_seat
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn assert_no_season_leaks(
        frames: &[CapturedSeasonDraw],
        mandates: &[MandateLeakSpec],
        salt_hexes: &[String],
        digests: &[[u8; 32]],
        drawn_shock_bps_by_turn: &[(u8, u8, league_core::Bps)],
    ) {
        if let Err(err) = check_season_leaks(
            frames,
            mandates,
            salt_hexes,
            digests,
            drawn_shock_bps_by_turn,
        ) {
            panic!("{err}");
        }
    }

    fn must_ok<T, E: std::fmt::Display>(res: Result<T, E>, ctx: &str) -> T {
        match res {
            Ok(v) => v,
            Err(err) => panic!("{ctx}: {err}"),
        }
    }

    fn must_some<T>(opt: Option<T>, ctx: &str) -> T {
        match opt {
            Some(v) => v,
            None => panic!("expected Some for {ctx}"),
        }
    }

    fn must_err<T: std::fmt::Debug, E>(res: Result<T, E>, ctx: &str) -> E {
        match res {
            Ok(v) => panic!("expected Err for {ctx}, got Ok({v:?})"),
            Err(err) => err,
        }
    }

    #[test]
    fn host_session_isolates_per_seat_observations_sweeps_persists_and_renders() {
        let mut session = must_ok(
            TuiHostSession::from_standard_setup(TableId(81_001), 4, 1, 7),
            "standard club setup",
        );
        assert_eq!(session.seat_count(), 4);
        assert_eq!(session.turn(), 1);
        assert_eq!(session.phase(), TurnPhase::TalkAndMarket);
        assert!(session.public_receipts().is_empty());

        let all_obs = must_ok(
            session.build_all_seat_observations(),
            "all seat observations",
        );
        assert_eq!(all_obs.len(), 4);
        for (s, obs) in all_obs.iter().enumerate() {
            assert_eq!(usize::from(obs.seat), s);
            let own = must_some(obs.own_mandate(), "own_mandate attached");
            assert_eq!(obs.own_mandate(), Some(own));
            let obs_dbg = format!("{obs:?}");
            assert!(!obs_dbg.contains(&format!("{}", own.bonus_equity)));
            for (r, rival_obs) in all_obs.iter().enumerate() {
                if r != s {
                    let rival_mandate = must_some(rival_obs.own_mandate(), "rival mandate");
                    if rival_mandate != own {
                        assert_ne!(
                            obs.own_mandate(),
                            Some(rival_mandate),
                            "seat {s} observation leaked rival seat {r}'s mandate"
                        );
                    }
                }
            }
        }

        let mut terminal = must_ok(Terminal::new(TestBackend::new(80, 10)), "TestBackend");
        must_ok(
            terminal.draw(|frame| {
                must_ok(
                    session.render_seat_frame(frame, Seat(0), false),
                    "render seat 0",
                );
            }),
            "draw seat 0",
        );
        let text_std = screen_text(&terminal);
        assert!(text_std.contains("Table #81001 | Turn 1"));
        assert!(text_std.contains("Seat 0 View"));

        let receipt = must_ok(
            session.commit_reveal_and_sweep(&BTreeMap::new()),
            "commit reveal sweep",
        );
        assert_eq!(receipt.turn, 1);
        assert_eq!(session.turn(), 2);
        assert_eq!(session.public_receipts().len(), 1);

        let dir = std::env::temp_dir().join(format!("ml_tui_host_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save_path = dir.join("tui-session.save.json");
        let seal_path = dir.join("tui-session.seal");
        must_ok(
            session.write_save_and_seal(&save_path, &seal_path),
            "write save and seal",
        );
        let reloaded = must_ok(
            TuiHostSession::read_save_and_seal(&save_path, &seal_path, None),
            "reload",
        );
        assert_eq!(reloaded.turn(), 2);
        assert_eq!(reloaded.public_receipts().len(), 1);
        must_ok(TuiHostSession::wipe_seal_file(&seal_path), "wipe seal");
        assert!(!seal_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_session_from_ring_table_renders_commodity_names_and_plain_codes() {
        let ring = dev_ring_table(1);
        let session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_002), &[0], 11),
            "ring table session",
        );
        let mut terminal = must_ok(Terminal::new(TestBackend::new(84, 10)), "TestBackend");
        must_ok(
            terminal.draw(|frame| {
                must_ok(
                    session.render_seat_frame(frame, Seat(0), false),
                    "render in-world names",
                );
            }),
            "draw in-world names",
        );
        let in_world = screen_text(&terminal);
        assert!(in_world.contains("Clearinghouse Marks [CRED]"));
        assert!(in_world.contains('['));

        must_ok(
            terminal.draw(|frame| {
                must_ok(
                    session.render_seat_frame(frame, Seat(0), true),
                    "render plain codes",
                );
            }),
            "draw plain codes",
        );
        let plain = screen_text(&terminal);
        assert!(plain.contains("CRED:"));
        assert!(!plain.contains("Clearinghouse Marks [CRED]"));
    }

    #[test]
    fn host_draws_rich_view_models_and_maps_crossterm_keys() {
        for (raw_code, expected) in [
            (KeyCode::Char('q'), SeatKeyCode::Char('q')),
            (KeyCode::Enter, SeatKeyCode::Enter),
            (KeyCode::Esc, SeatKeyCode::Esc),
            (KeyCode::Tab, SeatKeyCode::Tab),
            (KeyCode::BackTab, SeatKeyCode::BackTab),
            (KeyCode::Backspace, SeatKeyCode::Backspace),
            (KeyCode::Delete, SeatKeyCode::Delete),
            (KeyCode::Up, SeatKeyCode::Up),
            (KeyCode::Down, SeatKeyCode::Down),
            (KeyCode::Left, SeatKeyCode::Left),
            (KeyCode::Right, SeatKeyCode::Right),
            (KeyCode::Home, SeatKeyCode::Home),
            (KeyCode::End, SeatKeyCode::End),
            (KeyCode::PageUp, SeatKeyCode::PageUp),
            (KeyCode::PageDown, SeatKeyCode::PageDown),
            (KeyCode::F(12), SeatKeyCode::F(12)),
            (KeyCode::Insert, SeatKeyCode::Unmapped),
        ] {
            let ev = must_some(
                map_crossterm_key(KeyEvent::new(
                    raw_code,
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
                )),
                "KeyEventKind::Press must map",
            );
            assert_eq!(ev.code, expected);
            assert!(ev.modifiers.ctrl && ev.modifiers.alt && ev.modifiers.shift);
            assert!(!ev.is_repeat);
        }

        let all_colors = [
            ViewColor::Reset,
            ViewColor::Black,
            ViewColor::Red,
            ViewColor::Green,
            ViewColor::Yellow,
            ViewColor::Blue,
            ViewColor::Magenta,
            ViewColor::Cyan,
            ViewColor::Gray,
            ViewColor::DarkGray,
            ViewColor::LightRed,
            ViewColor::LightGreen,
            ViewColor::LightYellow,
            ViewColor::LightBlue,
            ViewColor::LightMagenta,
            ViewColor::LightCyan,
            ViewColor::White,
            ViewColor::Rgb { r: 1, g: 2, b: 3 },
        ];
        for color in all_colors {
            let mut st = ViewStyle::plain().with_fg(color).with_bg(color);
            st.italic = true;
            let mapped = map_style(st);
            assert_eq!(mapped.fg, Some(map_color(color)));
        }

        let styled = ViewStyle::plain()
            .with_fg(ViewColor::Cyan)
            .with_bg(ViewColor::Black)
            .bold()
            .dim()
            .underlined()
            .reversed();
        let layout = league_seat_types::ScreenLayout {
            viewport: ViewportSize::new(80, 24),
            mode: ViewLayoutMode::StackedFallback,
            bands: vec![
                ViewZoneGroup {
                    axis: ViewAxis::Vertical,
                    hint: ViewSizeHint::Fixed(3),
                    zones: vec![ViewZoneSpec {
                        zone: ViewZoneId::HeaderBar,
                        hint: ViewSizeHint::Fixed(3),
                    }],
                },
                ViewZoneGroup {
                    axis: ViewAxis::Horizontal,
                    hint: ViewSizeHint::Min(8),
                    zones: vec![
                        ViewZoneSpec {
                            zone: ViewZoneId::PublicLedger,
                            hint: ViewSizeHint::Ratio { num: 1, den: 2 },
                        },
                        ViewZoneSpec {
                            zone: ViewZoneId::PrivateDrawer,
                            hint: ViewSizeHint::Min(10),
                        },
                    ],
                },
                ViewZoneGroup {
                    axis: ViewAxis::Vertical,
                    hint: ViewSizeHint::Fixed(1),
                    zones: vec![ViewZoneSpec {
                        zone: ViewZoneId::StatusLine,
                        hint: ViewSizeHint::Fixed(1),
                    }],
                },
            ],
        };
        let rich = SeatScreenView {
            layout,
            zones: vec![
                ViewZonePanel {
                    zone: ViewZoneId::HeaderBar,
                    panel: ViewPanel {
                        title: None,
                        alignment: ViewAlign::Right,
                        bordered: false,
                        tabs: None,
                        table: None,
                        rows: vec![ViewRow::from_plain("TOP HEADER".to_owned())],
                        selected_row: None,
                        scroll: None,
                    },
                },
                ViewZonePanel {
                    zone: ViewZoneId::PublicLedger,
                    panel: ViewPanel {
                        title: Some(ViewLabel::styled("Main Panel".to_owned(), styled)),
                        alignment: ViewAlign::Left,
                        bordered: true,
                        tabs: Some(ViewTabBar {
                            tabs: vec![ViewTabItem {
                                label: ViewLabel::plain("TabA".to_owned()),
                                enabled: true,
                            }],
                            active_index: 0,
                        }),
                        table: None,
                        rows: vec![
                            ViewRow::from_spans(vec![ViewSpan::styled(
                                "SELECTED".to_owned(),
                                styled,
                            )]),
                            ViewRow::from_plain("SECOND".to_owned()),
                        ],
                        selected_row: Some(0),
                        scroll: Some(ViewScroll {
                            offset: 0,
                            total: 2,
                        }),
                    },
                },
                ViewZonePanel {
                    zone: ViewZoneId::PrivateDrawer,
                    panel: ViewPanel {
                        title: Some(ViewLabel::plain("Side".to_owned())),
                        alignment: ViewAlign::Center,
                        bordered: true,
                        tabs: None,
                        table: None,
                        rows: vec![ViewRow::from_plain("SIDE TEXT".to_owned())],
                        selected_row: None,
                        scroll: None,
                    },
                },
            ],
            status_line: Some(ViewStatusLine {
                alert: None,
                left: vec![ViewSpan::plain("STATUS-L".to_owned())],
                right: vec![ViewSpan::plain("STATUS-R".to_owned())],
                style: ViewStyle::plain(),
            }),
            modal: Some(ViewModal {
                width_pct: 75,
                height_pct: 60,
                panel: ViewPanel {
                    title: Some(ViewLabel::plain("Modal".to_owned())),
                    alignment: ViewAlign::Center,
                    bordered: true,
                    tabs: None,
                    table: None,
                    rows: vec![ViewRow::from_plain("MODAL BODY".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
            }),
        };

        let mut terminal = must_ok(Terminal::new(TestBackend::new(80, 24)), "TestBackend");
        must_ok(
            terminal.draw(|frame| draw_screen_view(frame, &rich)),
            "draw rich view model",
        );
        let txt = screen_text(&terminal);
        assert!(txt.contains("TOP HEADER"));
        assert!(txt.contains("MODAL BODY"));
        assert!(txt.contains("STATUS-L | STATUS-R"));
    }

    #[test]
    fn intent_for_other_seat_is_refused_with_named_code_and_zero_state_change() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_003), &[0, 1], 19),
            "2-human session",
        );
        assert_eq!(session.active_human_seat(), Some(Seat(0)));

        let obs_before = must_ok(session.build_all_seat_observations(), "obs before");
        let ui0_before = must_some(session.seat_ui_state(Seat(0)), "ui0 before").clone();
        let ui1_before = must_some(session.seat_ui_state(Seat(1)), "ui1 before").clone();
        let b0_before = must_some(session.pending_bundle(Seat(0)), "b0 before").clone();
        let b1_before = must_some(session.pending_bundle(Seat(1)), "b1 before").clone();

        let err_inactive = must_err(
            session.apply_seat_intent(
                Seat(1),
                SeatIntent::submit_market_action(MarketAction::PostOffer {
                    seat: 1,
                    order: OfferProposal {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(0),
                        amount: 500,
                        price_per_unit_cred: 1_000,
                        domain_id: None,
                        is_hybrid: false,
                    },
                }),
            ),
            "seat 1 intent while seat 0 active must fail",
        );
        assert_eq!(err_inactive.code, "INACTIVE_SEAT_INTENT");

        let err_mismatch = must_err(
            session.apply_seat_intent(
                Seat(0),
                SeatIntent::submit_market_action(MarketAction::PostOffer {
                    seat: 1,
                    order: OfferProposal {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(0),
                        amount: 500,
                        price_per_unit_cred: 1_000,
                        domain_id: None,
                        is_hybrid: false,
                    },
                }),
            ),
            "actor seat 1 while seat 0 active must fail",
        );
        assert_eq!(err_mismatch.code, "SEAT_MISMATCH");

        let err_what_if = must_err(
            session.apply_seat_intent(
                Seat(0),
                SeatIntent::request_what_if(HumanWhatIfRequest {
                    seat: 1,
                    market_actions: Vec::new(),
                    cancel_lock_at: None,
                    bundle: SealedOrderBundle::default(),
                    tie_mode: PreviewTieMode::NeutralSeed,
                    assumptions: league_core::CounterpartyAssumptions::default(),
                }),
            ),
            "what-if for seat 1 while seat 0 active must fail",
        );
        assert_eq!(err_what_if.code, "SEAT_MISMATCH");

        let obs_after = must_ok(session.build_all_seat_observations(), "obs after");
        assert_eq!(obs_before, obs_after);
        assert_eq!(
            must_some(session.seat_ui_state(Seat(0)), "ui0 after"),
            &ui0_before
        );
        assert_eq!(
            must_some(session.seat_ui_state(Seat(1)), "ui1 after"),
            &ui1_before
        );
        assert_eq!(
            must_some(session.pending_bundle(Seat(0)), "b0 after"),
            &b0_before
        );
        assert_eq!(
            must_some(session.pending_bundle(Seat(1)), "b1 after"),
            &b1_before
        );
    }

    #[test]
    fn per_seat_state_never_crosses_seats_and_handoff_clears_all_free_text() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_004), &[0, 1], 23),
            "2-human session",
        );
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "TestBackend");

        must_ok(session.handle_key_event(key('2'), vp), "tab 2");
        must_ok(session.handle_key_event(key(']'), vp), "move section");
        type_text_in_mode(&mut session, 'e', "S0_DRAFT_ONLY_991", vp);
        type_text_in_mode(&mut session, 'n', "S0_NOTE_ONLY_992", vp);

        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw seat 0")),
            "draw seat 0",
        );
        let s0_txt = screen_text(&terminal);
        assert!(s0_txt.contains("S0_DRAFT_ONLY_991"));
        assert!(s0_txt.contains("S0_NOTE_ONLY_992"));

        must_ok(
            session.handle_key_event(ctrl_key('l'), vp),
            "lock and handoff",
        );
        assert!(session.is_curtain_open());
        let s0_after = must_some(session.seat_ui_state(Seat(0)), "seat 0 state");
        assert_eq!(s0_after.active_tab(), CenterTab::WorkshopDealsPolitics);
        assert_eq!(s0_after.selection().bundle_section_idx, 1);
        assert_eq!(s0_after.composer_draft(), "");
        assert_eq!(s0_after.whisper_draft(), "");
        assert_eq!(s0_after.notes_draft(), "");

        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw curtain")),
            "draw curtain",
        );
        let curtain_txt = screen_text(&terminal);
        assert!(!curtain_txt.contains("S0_DRAFT_ONLY_991"));
        assert!(!curtain_txt.contains("S0_NOTE_ONLY_992"));

        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        assert_eq!(session.active_human_seat(), Some(Seat(1)));

        for tab_key in ['1', '2', '3'] {
            must_ok(session.handle_key_event(key(tab_key), vp), "switch tab");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw seat 1")),
                "draw seat 1",
            );
            let s1_txt = screen_text(&terminal);
            assert!(!s1_txt.contains("S0_DRAFT_ONLY_991"));
            assert!(!s1_txt.contains("S0_NOTE_ONLY_992"));
        }
    }

    #[test]
    fn layout_renders_four_zones_at_100x30_stacked_at_80x24_and_too_small_below_80x24() {
        let ring = dev_ring_table(1);
        let session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_005), &[0], 29),
            "session",
        );

        let mut term_wide = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        must_ok(
            term_wide.draw(|f| must_ok(session.render_current_frame(f), "draw 100x30")),
            "draw 100x30",
        );
        let ledger_xy = must_some(
            find_text_coords(&term_wide, "Public Table & Ledger Mirror"),
            "ledger title",
        );
        let center_xy = must_some(
            find_text_coords(&term_wide, "Action & Order Composer"),
            "center title",
        );
        let drawer_xy = must_some(
            find_text_coords(&term_wide, "Private Vault"),
            "drawer title",
        );
        let header_xy = must_some(
            find_text_coords(&term_wide, "Merchant League — Table"),
            "header title",
        );
        assert!(header_xy.1 < ledger_xy.1);
        assert!(ledger_xy.0 < center_xy.0 && center_xy.0 < drawer_xy.0);
        let wide_txt = screen_text(&term_wide);
        assert!(wide_txt.contains("1-4:Tabs"));

        let mut term_stacked = must_ok(Terminal::new(TestBackend::new(80, 24)), "80x24");
        must_ok(
            term_stacked.draw(|f| must_ok(session.render_current_frame(f), "draw 80x24")),
            "draw 80x24",
        );
        let h80 = must_some(
            find_text_coords(&term_stacked, "Merchant League"),
            "80 header",
        );
        let l80 = must_some(find_text_coords(&term_stacked, "Public Table"), "80 ledger");
        let c80 = must_some(
            find_text_coords(&term_stacked, "Action & Order"),
            "80 center",
        );
        let p80 = must_some(
            find_text_coords(&term_stacked, "Private Vault"),
            "80 drawer",
        );
        assert!(h80.1 < l80.1 && l80.1 < c80.1 && c80.1 < p80.1);

        for (w, h) in [(79_u16, 23_u16), (55, 14)] {
            let mut term_small = must_ok(Terminal::new(TestBackend::new(w, h)), "small");
            must_ok(
                term_small.draw(|f| must_ok(session.render_current_frame(f), "draw small")),
                "draw small",
            );
            let small_txt = screen_text(&term_small);
            assert!(small_txt.contains("Terminal too small"));
            assert!(!small_txt.contains("Public Table & Ledger Mirror"));
            let lines: Vec<&str> = small_txt.lines().collect();
            let top_border = lines[0].trim();
            let bot_border = lines[lines.len() - 1].trim();
            assert!(top_border.starts_with('┌') && top_border.ends_with('┐'));
            assert!(bot_border.starts_with('└') && bot_border.ends_with('┘'));
        }
    }

    #[test]
    fn turn_zones_tabs_cancel_lock_and_30_field_chronicle_modal_work_end_to_end() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_006), &[0], 31),
            "session",
        );
        let vp = ViewportSize::new(120, 36);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(120, 36)), "TestBackend");

        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw t1 a")),
            "draw t1 a",
        );
        let pass_a_txt = screen_text(&terminal);
        assert!(pass_a_txt.contains("4: Diplomatic Desk"));
        assert!(pass_a_txt.contains("Clearinghouse Marks [CRED]"));
        assert!(pass_a_txt.contains("[OPEN BOOK]"));

        // Submit PostOffer in Pass A, then What-If Sandbox preview.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "submit PostOffer",
        );
        must_ok(session.handle_key_event(key('p'), vp), "run what-if");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw what-if")),
            "draw what-if",
        );
        assert!(screen_text(&terminal).contains("Preview T1 S0:"));

        // Lock Pass A -> Curtain -> Unlock into Sub-Pass B (`cancel_locked == true`).
        must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock pass A");
        assert!(session.is_curtain_open());
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        assert_eq!(session.pass(), PassKind::SubPassB);
        must_ok(session.handle_key_event(key('1'), vp), "tab 1");
        must_ok(session.handle_key_event(key(']'), vp), "select CancelOffer");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw t1 b")),
            "draw t1 b",
        );
        assert!(screen_text(&terminal).contains("[CANCEL LOCKED]"));
        assert!(screen_text(&terminal).contains("CancelOffer is BLOCKED"));

        let direct_cancel = must_err(
            session.apply_seat_intent(
                Seat(0),
                SeatIntent::submit_market_action(MarketAction::CancelOffer {
                    seat: 0,
                    offer_id: 1,
                }),
            ),
            "direct CancelOffer while cancel_locked must be refused by host",
        );
        assert_eq!(direct_cancel.code, "CANCEL_LOCKED");

        // Complete Sub-Pass B -> Sweep -> Turn 2 Curtain -> Open Sweep Chronicle modal.
        must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock pass B");
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space t2");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter t2",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        assert_eq!(session.turn(), 2);
        assert_eq!(session.public_receipts().len(), 1);

        must_ok(
            session.handle_key_event(key('r'), vp),
            "open chronicle modal",
        );
        let mut combined_modal = String::new();
        for _ in 0..4 {
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw modal")),
                "draw modal",
            );
            combined_modal.push_str(&screen_text(&terminal));
            combined_modal.push('\n');
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::PageDown), vp),
                "scroll modal",
            );
        }
        for key_name in [
            "turn:",
            "non_reveal_seats:",
            "regent_acted_seats:",
            "converted_to_ai:",
            "escrows_finished:",
            "escrows_cancelled_or_forfeited:",
            "atomic_swaps_settled:",
            "converter_batches_run:",
            "converter_orders_clamped:",
            "checks_cashed:",
            "checks_bounced:",
            "cartel_evictions:",
            "projects_completed:",
            "project_orders_clamped:",
            "total_upkeep_shortfall_debt:",
            "total_spoilage_clawed_back:",
            "broken_promises:",
            "elected_officers:",
            "charters_awarded:",
            "public_forecasts:",
            "newly_activated_shocks:",
            "cred_debt_repaid:",
            "charter_cred_burned:",
            "town_import_cred_spent:",
            "works_stipend_cred_minted:",
            "batch_trades_cleared:",
            "fills:",
            "wash_freeze_settlements:",
            "season_closed:",
            "pbrs_deltas:",
        ] {
            assert!(
                combined_modal.contains(key_name),
                "Chronicle modal on TestBackend missed `{key_name}`"
            );
        }
        assert!(!combined_modal.contains("newly_drawn_shocks"));
        assert!(!combined_modal.contains("post_state_digest"));
    }

    #[test]
    fn curtain_and_next_seat_first_buffer_exclude_all_previous_seat_private_values() {
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 1]);
        let (mut session, _headless, _dmap) =
            build_explicit_sessions(&ring, TableId(81_007), &[0, 1], deal_seed, [0x77; 32], 37);
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");

        let obs0_t1 = must_ok(session.build_seat_observation(Seat(0)), "obs0 t1");
        let obs1_t1 = must_ok(session.build_seat_observation(Seat(1)), "obs1 t1");
        let s0_mandate = mandate_short_marker(must_some(obs0_t1.own_mandate(), "m0").kind);
        let s1_mandate = mandate_short_marker(must_some(obs1_t1.own_mandate(), "m1").kind);
        assert_ne!(s0_mandate, s1_mandate);

        // Advance cleanly until Turn 8 while winning OracleAuditor for Seat 0 on Turn 6 (`bid = 2500`).
        while session.turn() < 8 {
            unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut Vec::new());
            if let Some(active) = session.active_human_seat() {
                if active == Seat(0) && session.turn() == 6 && session.pass() == PassKind::SubPassB
                {
                    must_ok(
                        session.apply_seat_intent(
                            Seat(0),
                            SeatIntent::update_bundle(BundleDraftAction::StageCharterBid(
                                CharterBidOrder {
                                    role: CharterRole::OracleAuditor,
                                    bid_cred: 2_500,
                                },
                            )),
                        ),
                        "bid OracleAuditor turn 6",
                    );
                }
                must_ok(
                    session.handle_key_event(ctrl_key('l'), vp),
                    "advance handoff",
                );
            }
        }
        // On Turn 8, `(8 - 1 + 0) % 4 == 3` (Bot), `offset=1` -> Seat(0) in SubPassA.
        unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut Vec::new());
        assert_eq!(session.turn(), 8);
        assert_eq!(session.active_human_seat(), Some(Seat(0)));

        let obs0_t8 = must_ok(session.build_seat_observation(Seat(0)), "obs0 t8");
        assert!(
            !obs0_t8.auditor_hints.is_empty(),
            "Seat 0 must hold an active Turn-8 OracleAuditor hint from Turn-7 draw"
        );
        let hint = obs0_t8.auditor_hints[0];
        let hint_marker = format!(
            "T{}->T{}->T{} S{}",
            hint.hint_turn, hint.forecast_turn, hint.realize_turn, hint.target_seat
        );

        // Stage a distinctive bundle entry (`debt_repayment_cred: 4321`) + What-If preview on Seat 0.
        must_ok(
            session.apply_seat_intent(
                Seat(0),
                SeatIntent::update_bundle(BundleDraftAction::SetDebtRepaymentCred(4_321)),
            ),
            "stage distinctive debt repayment",
        );
        must_ok(session.handle_key_event(key('p'), vp), "run What-If T8");
        must_ok(session.handle_key_event(key('2'), vp), "tab 2 check");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw s0 t8")),
            "draw s0 t8",
        );
        let s0_buf = screen_text(&terminal);
        assert!(s0_buf.contains(&s0_mandate));
        assert!(s0_buf.contains(&hint_marker));
        assert!(s0_buf.contains("debt_repay=4321"));

        must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock seat 0");
        assert!(session.is_curtain_open());
        // Pressing another key or Enter without Space must NOT unlock Curtain.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "enter without space stays locked",
        );
        assert!(session.is_curtain_open());
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw curtain")),
            "draw curtain",
        );
        let curtain_buf = screen_text(&terminal);
        assert!(curtain_buf.contains("Table #81007 | Turn 8"));
        assert!(curtain_buf.contains("Hand keyboard to Seat 1 (Boreal Guild)"));
        assert!(!curtain_buf.contains(&s0_mandate));
        assert!(!curtain_buf.contains(&s1_mandate));
        assert!(!curtain_buf.contains(&hint_marker));
        assert!(!curtain_buf.contains("4321"));
        assert!(!curtain_buf.contains("Preview T8 S0:"));
        assert!(!curtain_buf.contains("locked at"));

        // Confirm Space then Enter and verify Seat 1's first buffer leaks zero Seat 0 private items.
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        assert_eq!(session.active_human_seat(), Some(Seat(1)));
        for tab in ['1', '2', '3'] {
            must_ok(session.handle_key_event(key(tab), vp), "seat 1 tab");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw seat 1")),
                "draw seat 1",
            );
            let s1_buf = screen_text(&terminal);
            assert!(!s1_buf.contains(&s0_mandate));
            assert!(!s1_buf.contains(&hint_marker));
            assert!(!s1_buf.contains("4321"));
            assert!(!s1_buf.contains("Preview T8 S0:"));
        }
    }

    #[test]
    fn one_human_plus_club_bots_plays_dev_seed_turn1_to_awaiting_mandate_reveal_leak_free() {
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut session, mut headless, _dmap) =
            build_explicit_sessions(&ring, TableId(81_008), &[0], deal_seed, [0x77; 32], 41);
        let dir = std::env::temp_dir().join(format!("ml_season_1h_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir 1h");
        let save_path = dir.join("club-81008.save.json");
        let seal_path = dir.join("club-81008.seal");
        let replay_path = dir.join("club-81008.replay.json");
        session.enable_autosave(save_path.clone(), seal_path.clone());

        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let mut frames: Vec<CapturedSeasonDraw> = Vec::new();
        let mut opened_chronicle = false;
        let mut did_mid_resume = false;
        let n = usize::from(headless.seat_count());

        while session.phase() == TurnPhase::TalkAndMarket {
            let t = session.turn();
            if t == 5 && session.pass() == PassKind::SubPassA && !did_mid_resume {
                did_mid_resume = true;
                assert!(
                    session.is_curtain_open(),
                    "Turn 5 Pass A must start behind Curtain"
                );
                must_ok(
                    session.write_save_and_seal(&save_path, &seal_path),
                    "mid-season 1h save",
                );
                let mut resumed = must_ok(
                    TuiHostSession::read_save_and_seal(
                        &save_path,
                        &seal_path,
                        session.commodities.clone(),
                    ),
                    "mid-season 1h resume",
                );
                assert!(
                    resumed.is_curtain_open(),
                    "mid-season resume must land behind a Curtain"
                );
                resumed.enable_autosave(save_path.clone(), seal_path.clone());
                session = resumed;
            }
            let cur_pass = session.pass();

            unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut frames);
            let seat = must_some(session.active_human_seat(), "active seat 0");
            assert_eq!(seat, Seat(0));

            if cur_pass == PassKind::SubPassA {
                if t == 1 {
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                        "submit PostOffer T1",
                    );
                }
                must_ok(session.handle_key_event(key('p'), vp), "what-if preview");
                if !opened_chronicle && !session.public_receipts().is_empty() {
                    opened_chronicle = true;
                    must_ok(
                        session.handle_key_event(key('r'), vp),
                        "open chronicle modal",
                    );
                    draw_and_capture(&session, &mut terminal, vp, t, Some(0), &mut frames);
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::PageDown), vp),
                        "scroll chronicle modal",
                    );
                    draw_and_capture(&session, &mut terminal, vp, t, Some(0), &mut frames);
                    must_ok(
                        session.handle_key_event(key('r'), vp),
                        "close chronicle modal",
                    );
                }
                for offset in 0..n {
                    let s = u8::try_from((usize::from(t - 1) + offset) % n).unwrap_or(0);
                    if s == 0 {
                        if t == 1 {
                            must_ok(
                                headless.apply_market_action(MarketAction::PostOffer {
                                    seat: 0,
                                    order: OfferProposal {
                                        side: OfferSide::Buy,
                                        good: AssetId::Raw(1),
                                        amount: 1_000,
                                        price_per_unit_cred: 1_200,
                                        domain_id: None,
                                        is_hybrid: false,
                                    },
                                }),
                                "headless PostOffer T1",
                            );
                        }
                    } else {
                        let obs = must_ok(headless.observe_seat(Seat(s)), "headless bot obs A");
                        let m = *must_some(obs.own_mandate(), "bot mandate A");
                        for act in ClubBot::new(headless.bot_tie_seed()).plan_pass_a(&obs, &m) {
                            must_ok(headless.apply_market_action(act), "headless bot A");
                        }
                    }
                }
                must_ok(headless.begin_cancel_lock(), "headless cancel lock 1h");
            } else {
                let mut headless_bundles = vec![SealedOrderBundle::default(); n];
                if t <= 20 {
                    must_ok(session.handle_key_event(key('2'), vp), "tab 2");
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                        "stage converter",
                    );
                    BundleDraftAction::SetConverterRun(ConverterRunOrder {
                        recipe_idx: 0,
                        runs: 1,
                    })
                    .apply_to(&mut headless_bundles[0]);
                }
                if t.is_multiple_of(4) {
                    let op = BundleDraftAction::SetCouncilVote(Some(CouncilVoteBallot {
                        trade_minister: 0,
                        cartel_chair: 1,
                    }));
                    op.apply_to(&mut headless_bundles[0]);
                    must_ok(
                        session.apply_seat_intent(Seat(0), SeatIntent::update_bundle(op)),
                        "stage turn 4n vote",
                    );
                }
                if t == 6 {
                    let op = BundleDraftAction::StageCharterBid(CharterBidOrder {
                        role: CharterRole::OracleAuditor,
                        bid_cred: 2_500,
                    });
                    op.apply_to(&mut headless_bundles[0]);
                    must_ok(
                        session.apply_seat_intent(Seat(0), SeatIntent::update_bundle(op)),
                        "stage turn 6 charter bid",
                    );
                }
                for offset in 0..n {
                    let s = u8::try_from((usize::from(t - 1) + offset) % n).unwrap_or(0);
                    if s != 0 {
                        let obs = must_ok(headless.observe_seat(Seat(s)), "headless bot obs B");
                        let m = *must_some(obs.own_mandate(), "bot mandate B");
                        let (acts, bundle) =
                            ClubBot::new(headless.bot_tie_seed()).plan_pass_b_and_bundle(&obs, &m);
                        for act in acts {
                            must_ok(headless.apply_market_action(act), "headless bot B");
                        }
                        headless_bundles[usize::from(s)] = bundle;
                    }
                }
                let mut reveals = BTreeMap::new();
                for s in 0..headless.seat_count() {
                    reveals.insert(
                        s,
                        OrderReveal {
                            bundle: std::mem::take(&mut headless_bundles[usize::from(s)]),
                            salt: must_ok(
                                ClubSessionCheckpoint::turn_reveal_salt(&headless, Seat(s)),
                                "headless salt",
                            ),
                        },
                    );
                }
                must_ok(
                    headless.commit_and_reveal_all(&reveals),
                    "headless commit 1h",
                );
                must_ok(headless.sweep_turn(), "headless sweep 1h");
            }
            draw_and_capture(&session, &mut terminal, vp, t, Some(0), &mut frames);
            must_ok(
                session.handle_key_event(ctrl_key('l'), vp),
                "lock and handoff",
            );
        }

        assert!(did_mid_resume, "1h season must exercise mid-season resume");
        assert!(
            opened_chronicle,
            "Chronicle modal must be opened during season"
        );
        assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
        assert_eq!(headless.phase(), TurnPhase::AwaitingMandateReveal);
        assert!(session.public_receipts().len() >= 24);
        assert_eq!(
            session.public_receipts().len(),
            headless.public_receipts().len()
        );
        for (idx, (tr, hr)) in session
            .public_receipts()
            .iter()
            .zip(headless.public_receipts().iter())
            .enumerate()
        {
            assert_eq!(
                must_ok(tr.to_json_string(), "tr json").as_bytes(),
                must_ok(hr.to_json_string(), "hr json").as_bytes(),
                "1h receipt {} diverged from headless",
                idx + 1
            );
        }

        // Capture AwaitingMandateReveal frames through N-1 reveals (all public standby, 0 mandates).
        for step_idx in 0..n {
            draw_and_capture(
                &session,
                &mut terminal,
                vp,
                session.turn(),
                None,
                &mut frames,
            );
            let post_txt = screen_text(&terminal);
            assert!(post_txt.contains("Session Standby"));
            assert!(!post_txt.contains("Private Vault"));
            assert!(post_txt.contains(&format!("{step_idx}/{n}")));
            if step_idx + 1 < n {
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "submit intermediate reveal",
                );
                assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
            }
        }

        // Final reveal triggers finalize_season() -> Completed 4-tab End-of-Season screen.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "submit final reveal",
        );
        assert_eq!(session.phase(), TurnPhase::Completed);

        let (_sb, log, _sec, _met) =
            must_ok(headless.finalize_club_season(), "finalize headless 1h");
        let (replay_out, _) = must_ok(replay_season_with_state_predicates(&log), "replay log");
        let mandates: Vec<MandateLeakSpec> = log
            .mandate_reveals
            .iter()
            .map(|r| build_mandate_leak_spec(&must_some(r.as_ref(), "revealed mandate").mandate))
            .collect();
        let salt_hexes: Vec<String> = log
            .mandate_reveals
            .iter()
            .map(|r| {
                must_some(r.as_ref(), "rev")
                    .salt
                    .0
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            })
            .collect();
        let mut drawn_shocks = Vec::new();
        for lt in &log.turns {
            for shock in &lt.drawn_shocks {
                drawn_shocks.push((shock.realize_turn, shock.forecast_turn, shock.magnitude_bps));
            }
        }
        assert_no_season_leaks(
            &frames,
            &mandates,
            &salt_hexes,
            &replay_out.state_digests,
            &drawn_shocks,
        );

        // Inspect all 4 End-of-Season tabs and verify secrets/salts/digests stay absent, then export replay.
        for (tab_key, expected_text) in [
            ('1', "Final Standings"),
            ('2', "Unsealed Turn-1 Private Charter Mandates"),
            ('3', "HoldingMark"),
            ('4', "Replay Export"),
        ] {
            must_ok(session.handle_key_event(key(tab_key), vp), "eos tab");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw eos")),
                "draw eos",
            );
            let eos_txt = screen_text(&terminal);
            assert!(
                eos_txt.contains(expected_text),
                "missing {expected_text}:\n{eos_txt}"
            );
            for salt in &salt_hexes {
                assert!(!eos_txt.contains(salt));
                assert!(!eos_txt.contains(&salt[..8]));
            }
            for dig in &replay_out.state_digests {
                let dhex: String = dig[..4].iter().map(|b| format!("{b:02x}")).collect();
                assert!(
                    !eos_txt.contains(&dhex),
                    "End-of-Season leaked digest {dhex}"
                );
            }
        }
        assert!(seal_path.exists());
        must_ok(session.handle_key_event(key('e'), vp), "export replay 1h");
        assert!(!seal_path.exists(), "export must wipe .seal");
        assert!(replay_path.exists(), "export must write replay json");
        let parsed = must_ok(
            SeasonReplayLog::from_club_json_slice(&must_ok(std::fs::read(&replay_path), "read")),
            "parse exported club replay 1h",
        );
        assert_eq!(parsed.turns.len(), log.turns.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_humans_plus_bots_season_matches_headless_public_receipts_byte_for_byte() {
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 1]);
        let (mut session, mut headless, _dmap) =
            build_explicit_sessions(&ring, TableId(81_009), &[0, 1], deal_seed, [0x77; 32], 43);
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let mut frames: Vec<CapturedSeasonDraw> = Vec::new();
        let n = usize::from(headless.seat_count());
        let mut opened_chronicle = false;
        let mut did_mid_resume = false;
        let dir = std::env::temp_dir().join(format!("ml_season_2h_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir 2h");
        let save_path = dir.join("club-81009.save.json");
        let seal_path = dir.join("club-81009.seal");
        let replay_path = dir.join("club-81009.replay.json");
        session.enable_autosave(save_path.clone(), seal_path.clone());

        while session.phase() == TurnPhase::TalkAndMarket {
            let turn = headless.turn();
            let mut headless_bundles = vec![SealedOrderBundle::default(); n];
            if turn == 5 && !did_mid_resume {
                did_mid_resume = true;
                assert!(
                    session.is_curtain_open(),
                    "Turn 5 must open behind Seat 0's Curtain"
                );
                must_ok(
                    session.write_save_and_seal(&save_path, &seal_path),
                    "mid-season 2h save",
                );
                let mut resumed = must_ok(
                    TuiHostSession::read_save_and_seal(
                        &save_path,
                        &seal_path,
                        session.commodities.clone(),
                    ),
                    "mid-season 2h resume",
                );
                assert!(
                    resumed.is_curtain_open(),
                    "mid-season 2h resume must land behind a Curtain"
                );
                resumed.enable_autosave(save_path.clone(), seal_path.clone());
                session = resumed;
            }

            // Sub-Pass A across rotating seat order.
            for offset in 0..n {
                let s = u8::try_from((usize::from(turn - 1) + offset) % n).unwrap_or(0);
                if s < 2 {
                    unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut frames);
                    assert_eq!(session.active_human_seat(), Some(Seat(s)));
                    if s == 0 {
                        // Drive Seat 0 via keyboard events on Tab 1 and Sweep Chronicle modal.
                        if turn == 1 {
                            must_ok(
                                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                                "tui key submit PostOffer",
                            );
                            let default_action = MarketAction::PostOffer {
                                seat: 0,
                                order: OfferProposal {
                                    side: OfferSide::Buy,
                                    good: AssetId::Raw(1),
                                    amount: 1_000,
                                    price_per_unit_cred: 1_200,
                                    domain_id: None,
                                    is_hybrid: false,
                                },
                            };
                            must_ok(
                                headless.apply_market_action(default_action),
                                "headless PostOffer matching Seat 0 key submit",
                            );
                        }
                        if !opened_chronicle && !session.public_receipts().is_empty() {
                            opened_chronicle = true;
                            must_ok(
                                session.handle_key_event(key('r'), vp),
                                "open chronicle modal",
                            );
                            draw_and_capture(
                                &session,
                                &mut terminal,
                                vp,
                                turn,
                                Some(s),
                                &mut frames,
                            );
                            must_ok(
                                session.handle_key_event(key_code(SeatKeyCode::PageDown), vp),
                                "scroll chronicle modal",
                            );
                            draw_and_capture(
                                &session,
                                &mut terminal,
                                vp,
                                turn,
                                Some(s),
                                &mut frames,
                            );
                            must_ok(
                                session.handle_key_event(key_code(SeatKeyCode::Esc), vp),
                                "close chronicle modal",
                            );
                        }
                    } else if turn == 1 {
                        let action = MarketAction::PostOffer {
                            seat: s,
                            order: OfferProposal {
                                side: OfferSide::Buy,
                                good: AssetId::Raw((s + 1) % 4),
                                amount: 500,
                                price_per_unit_cred: 1_000,
                                domain_id: None,
                                is_hybrid: false,
                            },
                        };
                        must_ok(
                            session.apply_seat_intent(
                                Seat(s),
                                SeatIntent::submit_market_action(action.clone()),
                            ),
                            "tui pass a action",
                        );
                        must_ok(
                            headless.apply_market_action(action),
                            "headless pass a action",
                        );
                    }
                    draw_and_capture(&session, &mut terminal, vp, turn, Some(s), &mut frames);
                    must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock human A");
                } else {
                    let obs = must_ok(headless.observe_seat(Seat(s)), "bot obs A");
                    let m = *must_some(obs.own_mandate(), "bot mandate A");
                    for act in ClubBot::new(headless.bot_tie_seed()).plan_pass_a(&obs, &m) {
                        must_ok(headless.apply_market_action(act), "headless bot A");
                    }
                }
            }

            must_ok(headless.begin_cancel_lock(), "headless cancel lock");

            // Sub-Pass B across rotating seat order.
            for offset in 0..n {
                let s = u8::try_from((usize::from(turn - 1) + offset) % n).unwrap_or(0);
                if s < 2 {
                    unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut frames);
                    assert_eq!(session.active_human_seat(), Some(Seat(s)));
                    if turn <= 12 {
                        let op = BundleDraftAction::SetConverterRun(ConverterRunOrder {
                            recipe_idx: 0,
                            runs: 1,
                        });
                        op.apply_to(&mut headless_bundles[usize::from(s)]);
                        if s == 0 {
                            must_ok(session.handle_key_event(key('2'), vp), "seat 0 tab 2 key");
                            must_ok(
                                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                                "seat 0 key stage converter",
                            );
                        } else {
                            must_ok(
                                session.apply_seat_intent(Seat(s), SeatIntent::update_bundle(op)),
                                "tui stage converter",
                            );
                        }
                    }
                    if turn.is_multiple_of(4) {
                        let op = BundleDraftAction::SetCouncilVote(Some(CouncilVoteBallot {
                            trade_minister: 0,
                            cartel_chair: 1,
                        }));
                        op.apply_to(&mut headless_bundles[usize::from(s)]);
                        must_ok(
                            session.apply_seat_intent(Seat(s), SeatIntent::update_bundle(op)),
                            "tui stage vote",
                        );
                    }
                    if turn.is_multiple_of(6) {
                        let op = BundleDraftAction::StageCharterBid(CharterBidOrder {
                            role: CharterRole::OracleAuditor,
                            bid_cred: if s == 0 { 1_500 } else { 200 },
                        });
                        op.apply_to(&mut headless_bundles[usize::from(s)]);
                        must_ok(
                            session.apply_seat_intent(Seat(s), SeatIntent::update_bundle(op)),
                            "tui stage charter bid",
                        );
                    }
                    draw_and_capture(&session, &mut terminal, vp, turn, Some(s), &mut frames);
                    must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock human B");
                } else {
                    let obs = must_ok(headless.observe_seat(Seat(s)), "bot obs B");
                    let m = *must_some(obs.own_mandate(), "bot mandate B");
                    let (acts, bundle) =
                        ClubBot::new(headless.bot_tie_seed()).plan_pass_b_and_bundle(&obs, &m);
                    for act in acts {
                        must_ok(headless.apply_market_action(act), "headless bot B");
                    }
                    headless_bundles[usize::from(s)] = bundle;
                }
            }

            let mut reveals = BTreeMap::new();
            for s in 0..headless.seat_count() {
                reveals.insert(
                    s,
                    OrderReveal {
                        bundle: std::mem::take(&mut headless_bundles[usize::from(s)]),
                        salt: must_ok(
                            ClubSessionCheckpoint::turn_reveal_salt(&headless, Seat(s)),
                            "headless salt",
                        ),
                    },
                );
            }
            must_ok(headless.commit_and_reveal_all(&reveals), "headless commit");
            must_ok(headless.sweep_turn(), "headless sweep");
        }

        assert!(
            did_mid_resume,
            "2-human season must exercise mid-season resume"
        );
        assert!(opened_chronicle, "2-human season must open Chronicle modal");
        assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
        assert_eq!(headless.phase(), TurnPhase::AwaitingMandateReveal);

        let tui_receipts = session.public_receipts();
        let headless_receipts = headless.public_receipts();
        assert_eq!(tui_receipts.len(), headless_receipts.len());
        assert!(tui_receipts.len() >= 24);
        for (idx, (tr, hr)) in tui_receipts
            .iter()
            .zip(headless_receipts.iter())
            .enumerate()
        {
            let tj = must_ok(tr.to_json_string(), "serialize tui receipt");
            let hj = must_ok(hr.to_json_string(), "serialize headless receipt");
            assert_eq!(
                tj.as_bytes(),
                hj.as_bytes(),
                "receipt {} diverged between TUI and headless",
                idx + 1
            );
        }

        // Capture every AwaitingMandateReveal frame before the final reveal -> standby only.
        for step_idx in 0..n {
            draw_and_capture(
                &session,
                &mut terminal,
                vp,
                headless.turn(),
                None,
                &mut frames,
            );
            let post_txt = screen_text(&terminal);
            assert!(post_txt.contains("Session Standby"));
            assert!(!post_txt.contains("Private Vault"));
            assert!(post_txt.contains(&format!("{step_idx}/{n}")));
            if step_idx + 1 < n {
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "2h reveal step",
                );
                assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
            }
        }

        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "2h final reveal",
        );
        assert_eq!(session.phase(), TurnPhase::Completed);

        let (_sb, log, _sec, _met) =
            must_ok(headless.finalize_club_season(), "finalize 2-human headless");
        let (replay_out, _) = must_ok(replay_season_with_state_predicates(&log), "replay 2-human");
        let mandates: Vec<MandateLeakSpec> = log
            .mandate_reveals
            .iter()
            .map(|r| build_mandate_leak_spec(&must_some(r.as_ref(), "rev").mandate))
            .collect();
        let salt_hexes: Vec<String> = log
            .mandate_reveals
            .iter()
            .map(|r| {
                must_some(r.as_ref(), "rev")
                    .salt
                    .0
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            })
            .collect();
        let mut drawn_shocks = Vec::new();
        for lt in &log.turns {
            for shock in &lt.drawn_shocks {
                drawn_shocks.push((shock.realize_turn, shock.forecast_turn, shock.magnitude_bps));
            }
        }
        assert_no_season_leaks(
            &frames,
            &mandates,
            &salt_hexes,
            &replay_out.state_digests,
            &drawn_shocks,
        );

        // Render all 4 End-of-Season tabs, check 0 salt/digest leaks, then export replay & wipe .seal.
        for (tab_key, expected) in [
            ('1', "Final Standings"),
            ('2', "Unsealed Turn-1 Private Charter Mandates"),
            ('3', "HoldingMark"),
            ('4', "Replay Export"),
        ] {
            must_ok(session.handle_key_event(key(tab_key), vp), "2h eos tab");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw 2h eos")),
                "draw 2h eos",
            );
            let txt = screen_text(&terminal);
            assert!(txt.contains(expected), "2h eos missing {expected}:\n{txt}");
            for salt in &salt_hexes {
                assert!(!txt.contains(salt));
                assert!(!txt.contains(&salt[..8]));
            }
            for dig in &replay_out.state_digests {
                let dhex: String = dig[..4].iter().map(|b| format!("{b:02x}")).collect();
                assert!(!txt.contains(&dhex), "2h eos leaked digest {dhex}");
            }
        }
        assert!(seal_path.exists());
        must_ok(session.handle_key_event(key('e'), vp), "2h export replay");
        assert!(!seal_path.exists(), "2h export must wipe .seal");
        assert!(replay_path.exists(), "2h export must write replay");
        let parsed = must_ok(
            SeasonReplayLog::from_club_json_slice(&must_ok(std::fs::read(&replay_path), "read")),
            "parse 2h replay",
        );
        assert_eq!(parsed.turns.len(), log.turns.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_buffers_scrub_error_and_refusal_secrets_while_preserving_display_phrases() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_010), &[0], 47),
            "session",
        );
        let vp_small = ViewportSize::new(80, 24);
        let vp_wide = ViewportSize::new(100, 30);
        let mut term_80 = must_ok(Terminal::new(TestBackend::new(80, 24)), "80x24");
        let mut term_100 = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");

        // 1. Secret-bearing host error banner reaches buffer strictly scrubbed at 80x24 and 100x30.
        session.record_scrubbed_host_error(
            "HOST_ERR",
            "leaked sEd7N5k8mQp2rT9vW3xY6zA4bC1d OPENROUTER_API_KEY=sk-secret-value Bearer tok_live_999 sk-proj-secret123",
        );
        for (term, label) in [(&mut term_80, "80x24"), (&mut term_100, "100x30")] {
            must_ok(
                term.draw(|f| must_ok(session.render_current_frame(f), label)),
                label,
            );
            let err_buf = screen_text(term);
            assert!(
                err_buf.contains("REFUSED [HOST_ERR]:"),
                "missing banner at {label}"
            );
            assert!(
                err_buf.contains("[REDACTED]"),
                "missing [REDACTED] at {label}"
            );
            for secret in [
                "sEd7N5k8mQp2rT9vW3xY6zA4bC1d",
                "sk-secret-value",
                "tok_live_999",
                "sk-proj-secret123",
            ] {
                assert!(
                    !err_buf.contains(secret),
                    "TUI leaked `{secret}` at {label}"
                );
            }
        }

        // 2. Display-text paths + Part A over-redaction phrases render verbatim on TestBackend
        // at 80x24 (full 78-col stacked drawer) and 100x30 without triggering false-positive `[REDACTED]`.
        let obs = must_ok(session.build_seat_observation(Seat(0)), "obs");
        let over_redaction_phrases = [
            "risk-or-reward",
            "ask-or-tell",
            "desk-proj-alpha",
            "SKU SK-PROJ-1234",
            "class=\"btn-bearer active\"",
            "the standard bearer of",
        ];
        for phrase in over_redaction_phrases {
            let mut s = SeatUiState::new();
            s = league_seat_ui::handle_seat_key(
                &obs,
                s,
                PassKind::SubPassA,
                None,
                vp_small,
                key('n'),
            )
            .state;
            for ch in phrase.chars() {
                s = league_seat_ui::handle_seat_key(
                    &obs,
                    s,
                    PassKind::SubPassA,
                    None,
                    vp_small,
                    key(ch),
                )
                .state;
            }
            s = league_seat_ui::handle_seat_key(
                &obs,
                s,
                PassKind::SubPassA,
                None,
                vp_small,
                key_code(SeatKeyCode::Enter),
            )
            .state;
            for _ in 0..20 {
                s = league_seat_ui::handle_seat_key(
                    &obs,
                    s,
                    PassKind::SubPassA,
                    None,
                    vp_small,
                    key_code(SeatKeyCode::Down),
                )
                .state;
            }
            let view_80 =
                league_seat_ui::render_turn_screen(&obs, &s, PassKind::SubPassA, None, vp_small);
            must_ok(
                term_80.draw(|f| draw_screen_view(f, &view_80)),
                "draw over-redaction phrase 80x24",
            );
            let txt_80 = screen_text(&term_80);
            assert!(
                txt_80.contains(phrase),
                "80x24 TUI buffer altered over-redaction phrase `{phrase}`:\n{txt_80}"
            );
            assert!(!txt_80.contains("[REDACTED]"));

            let view_100 =
                league_seat_ui::render_turn_screen(&obs, &s, PassKind::SubPassA, None, vp_wide);
            must_ok(
                term_100.draw(|f| draw_screen_view(f, &view_100)),
                "draw over-redaction phrase 100x30",
            );
            let txt_100 = screen_text(&term_100);
            let clip_24: String = phrase.chars().take(24).collect();
            assert!(
                txt_100.contains(&clip_24),
                "100x30 TUI buffer altered clipped over-redaction phrase `{clip_24}`:\n{txt_100}"
            );
            assert!(!txt_100.contains("[REDACTED]"));
        }

        // 3. Raw secret injected into What-If result is scrubbed inside `apply_seat_intent(RequestWhatIf)`
        // and reaches TestBackend at supported sizes (80x24 and 100x30) strictly scrubbed.
        let dummy_state = obs.seats[0].clone();
        session.last_errors[0] = None;
        session.injected_raw_what_if = Some(WhatIfPreview {
            seat: 0,
            turn: 1,
            baseline_predicates: obs.baseline_predicates.clone(),
            pre_seat_state: dummy_state.clone(),
            post_market_seat_state: dummy_state.clone(),
            post_sweep_seat_state: dummy_state,
            post_sweep_predicates: obs.baseline_predicates.clone(),
            close_mark_caveat: HYPOTHETICAL_CLOSE_MARK_CAVEAT.to_owned(),
            refused_market_actions: vec![RefusedActionPreview {
                action_index: 0,
                error_code: "CANCEL_LOCKED".to_owned(),
                message: "bad key sk-ant-secret_999 leaked sEd7N5k8mQp2rT9vW3xY6zA4bC1d".to_owned(),
            }],
            converter_orders: Vec::new(),
            project_orders: Vec::new(),
            swap_orders: Vec::new(),
            check_orders: Vec::new(),
            escrow_orders: Vec::new(),
            upkeep: SeatUpkeepPreview {
                upkeep_good: 3,
                upkeep_required: 1_800,
                paid_with_refined: 1_800,
                debt_interest_accrued: 0,
                new_shortfall_debt: 0,
                debt_repaid_cred: 0,
            },
            spoilage: SeatSpoilagePreview {
                perishable_spoiled_units: 0,
            },
            public_fills: Vec::new(),
            step0_to_7_receipt: Step0To7SweepSummary {
                turn: 1,
                non_reveal_seats: Vec::new(),
                regent_acted_seats: Vec::new(),
                converted_to_ai: Vec::new(),
                escrows_finished: Vec::new(),
                escrows_cancelled_or_forfeited: Vec::new(),
                atomic_swaps_settled: 0,
                converter_batches_run: 0,
                converter_orders_clamped: 0,
                checks_cashed: Vec::new(),
                checks_bounced: Vec::new(),
                cartel_evictions: Vec::new(),
                projects_completed: 0,
                project_orders_clamped: 0,
                total_upkeep_shortfall_debt: 0,
                total_spoilage_clawed_back: 0,
                broken_promises: Vec::new(),
                elected_officers: None,
                charters_awarded: Vec::new(),
                cred_debt_repaid: 0,
                charter_cred_burned: 0,
                town_import_cred_spent: 0,
                works_stipend_cred_minted: 0,
                batch_trades_cleared: 0,
                fills: Vec::new(),
                wash_freeze_settlements: Vec::new(),
            },
        });
        must_ok(
            session.apply_seat_intent(
                Seat(0),
                SeatIntent::request_what_if(HumanWhatIfRequest {
                    seat: 0,
                    market_actions: Vec::new(),
                    cancel_lock_at: None,
                    bundle: SealedOrderBundle::default(),
                    tie_mode: PreviewTieMode::NeutralSeed,
                    assumptions: league_core::CounterpartyAssumptions::default(),
                }),
            ),
            "apply RequestWhatIf through host scrub path",
        );
        let stored_wi = must_some(
            must_some(session.seat_ui_state(Seat(0)), "ui0").what_if_preview(),
            "stored what-if preview",
        );
        assert!(
            stored_wi.refused_market_actions[0]
                .message
                .contains("[REDACTED]")
        );
        assert!(
            !stored_wi.refused_market_actions[0]
                .message
                .contains("sk-ant-secret_999")
        );
        assert!(
            !stored_wi.refused_market_actions[0]
                .message
                .contains("sEd7N5k8mQp2rT9vW3xY6zA4bC1d")
        );

        must_ok(session.handle_key_event(key('3'), vp_wide), "tab 3");
        let mut r_txt_80 = String::new();
        for _ in 0..4 {
            must_ok(
                term_80.draw(|f| must_ok(session.render_current_frame(f), "draw refusal 80x24")),
                "draw refusal 80x24",
            );
            r_txt_80.push_str(&screen_text(&term_80));
            r_txt_80.push('\n');
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::PageDown), vp_small),
                "scroll down to preview refusal",
            );
        }
        assert!(r_txt_80.contains("Refused Action #0: [CANCEL_LOCKED]"));
        assert!(r_txt_80.contains("[REDACTED]"));
        assert!(!r_txt_80.contains("sk-ant-secret_999"));
        assert!(!r_txt_80.contains("sEd7N5k8mQp2rT9vW3xY6zA4bC1d"));

        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Home), vp_wide),
            "reset scroll",
        );
        must_ok(
            term_100.draw(|f| must_ok(session.render_current_frame(f), "draw refusal 100x30")),
            "draw refusal 100x30",
        );
        let r_txt_100 = screen_text(&term_100);
        assert!(r_txt_100.contains("Refused Action #0: [CANCEL_LOCKED]"));
        assert!(r_txt_100.contains("[REDACTED]"));
        assert!(!r_txt_100.contains("sk-ant-secret_999"));

        // 4. All 61 commodity display catalog pairs + numeraire render verbatim without redaction at 80x24 & 100x30.
        let ui_raw = SeatUiState::new();
        let ui_refined = league_seat_ui::handle_seat_key(
            &obs,
            ui_raw.clone(),
            PassKind::SubPassA,
            None,
            vp_wide,
            key_code(SeatKeyCode::Down),
        )
        .state;
        let ui_refined = league_seat_ui::handle_seat_key(
            &obs,
            ui_refined,
            PassKind::SubPassA,
            None,
            vp_wide,
            key_code(SeatKeyCode::Right),
        )
        .state;
        for entry in COMMODITY_DISPLAY_CATALOG {
            let cmap = CommodityDisplayMap {
                numeraire_code: "CRED".to_owned(),
                numeraire_label: format_numeraire_display(false).to_owned(),
                seats: (0..4_u8)
                    .map(|seat| league_seat_types::SeatCommodityDisplay {
                        seat,
                        raw_code: entry.code.to_owned(),
                        raw_label: entry.raw_display(false),
                        refined_code: entry.code.to_owned(),
                        refined_label: entry.refined_display(false),
                    })
                    .collect(),
            };
            let v_raw = league_seat_ui::render_turn_screen(
                &obs,
                &ui_raw,
                PassKind::SubPassA,
                Some(&cmap),
                vp_wide,
            );
            must_ok(term_100.draw(|f| draw_screen_view(f, &v_raw)), "draw raw");
            let buf_raw = screen_text(&term_100);
            assert!(
                buf_raw.contains(&entry.raw_display(false)),
                "raw commodity `{}` missing from 100x30 TUI buffer",
                entry.raw_display(false)
            );
            assert!(!buf_raw.contains("[REDACTED]"));

            let v_ref = league_seat_ui::render_turn_screen(
                &obs,
                &ui_refined,
                PassKind::SubPassA,
                Some(&cmap),
                vp_wide,
            );
            must_ok(term_100.draw(|f| draw_screen_view(f, &v_ref)), "draw ref");
            let buf_ref = screen_text(&term_100);
            assert!(
                buf_ref.contains(&entry.refined_display(false)),
                "refined commodity `{}` missing from 100x30 TUI buffer",
                entry.refined_display(false)
            );
            assert!(!buf_ref.contains("[REDACTED]"));
        }

        // Verify unused imports aren't flagged by referencing TableMode / SeatConfig / deal_graded_mandates_with_entropy.
        let _ = (
            TableMode::Club,
            SeatConfig {
                seat: 0,
                identity: SeatIdentity::Human,
                initial_cred: 10_000,
                raw_yield_per_turn: 10_000,
                refined_project_value: 2_000,
                upkeep_good: 3,
                upkeep_amount: 1_000,
                initial_raw_tariff_bps: 800,
                initial_refined_tariff_bps: 600,
                perishable_decay_bps: 2_000,
                regent: None,
                converters: Vec::new(),
            },
            deal_graded_mandates_with_entropy,
        );
    }

    #[test]
    fn no_active_human_seat_draws_public_only_standby_across_quit_season_end_and_error() {
        let mut failures = Vec::new();
        let vp = ViewportSize::new(100, 30);

        // (a) Non-first human seat (Seat 1) presses q on Turn 1.
        {
            let ring = dev_ring_table(1);
            let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 1]);
            let (mut session, _, _) =
                build_explicit_sessions(&ring, TableId(81_101), &[0, 1], deal_seed, [0x77; 32], 51);
            let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
            must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock seat 0");
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(session.handle_key_event(key(' '), vp), "curtain space");
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "curtain enter",
            );
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            assert_eq!(session.active_human_seat(), Some(Seat(1)));
            must_ok(session.handle_key_event(key('q'), vp), "seat 1 quit");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw post-q a")),
                "draw post-q a",
            );
            let txt = screen_text(&terminal);
            if txt.contains("Private Vault") || txt.contains("Private Mandate") {
                failures.push(format!("(a) post-quit leaked Private Vault:\n{txt}"));
            }
            if !txt.contains("Session Standby") {
                failures.push("(a) post-quit missing neutral Session Standby view".to_owned());
            }
        }

        // (b) Single human Seat 0 quits on Turn 2 (where offset 0 is Seat 1 ClubBot).
        {
            let ring = dev_ring_table(1);
            let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
            let (mut session, _, _) =
                build_explicit_sessions(&ring, TableId(81_102), &[0], deal_seed, [0x77; 32], 53);
            let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
            must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock T1 A");
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(session.handle_key_event(key(' '), vp), "space T1 B");
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "enter T1 B",
            );
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock T1 B");
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(session.handle_key_event(key(' '), vp), "space T2 A");
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "enter T2 A",
            );
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            assert_eq!(session.turn(), 2);
            must_ok(session.handle_key_event(key('q'), vp), "seat 0 quit T2");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw post-q b")),
                "draw post-q b",
            );
            let txt = screen_text(&terminal);
            if txt.contains("Private Vault") || txt.contains("Private Mandate") {
                failures.push(format!("(b) T2 post-quit leaked Private Vault:\n{txt}"));
            }
            if !txt.contains("Session Standby") {
                failures.push("(b) T2 post-quit missing neutral Session Standby view".to_owned());
            }
        }

        // (c) Season end (`TurnPhase::AwaitingMandateReveal`) after final lock.
        {
            let ring = dev_ring_table(1);
            let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
            let (mut session, _, _) =
                build_explicit_sessions(&ring, TableId(81_103), &[0], deal_seed, [0x77; 32], 55);
            let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
            while session.phase() == TurnPhase::TalkAndMarket {
                unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut Vec::new());
                must_ok(session.handle_key_event(ctrl_key('l'), vp), "advance turn");
            }
            assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw season end")),
                "draw season end",
            );
            let txt = screen_text(&terminal);
            if txt.contains("Private Vault") || txt.contains("Private Mandate") {
                failures.push(format!("(c) season-end leaked Private Vault:\n{txt}"));
            }
            if !txt.contains("AwaitingMandateReveal") {
                failures
                    .push("(c) season-end missing AwaitingMandateReveal standby status".to_owned());
            }
        }

        // (d) Forced error inside `advance_after_human_lock` (invalid counterparty bundle in SubPassB).
        {
            let ring = dev_ring_table(1);
            let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
            let (mut session, _, _) =
                build_explicit_sessions(&ring, TableId(81_104), &[0], deal_seed, [0x77; 32], 57);
            let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
            must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock T1 A");
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(session.handle_key_event(key(' '), vp), "space T1 B");
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "enter T1 B",
            );
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            assert_eq!(session.pass(), PassKind::SubPassB);
            session.pending_bundles[0].contract_deliveries.push(
                league_seat_types::ContractDeliveryOrder {
                    counterparty: 99,
                    good: AssetId::Raw(0),
                    gross_amount: 100,
                    domain_id: None,
                    dual_escrow_id: None,
                },
            );
            let err = session.handle_key_event(ctrl_key('l'), vp);
            assert!(
                err.is_err(),
                "forced advance_after_human_lock error must return Err"
            );
            assert!(session.active_human_seat().is_none());
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw after error")),
                "draw after error",
            );
            let txt = screen_text(&terminal);
            if txt.contains("Private Vault") || txt.contains("Private Mandate") {
                failures.push(format!("(d) forced error leaked Private Vault:\n{txt}"));
            }
            if !txt.contains("Session Standby") || !txt.contains("REFUSED [") {
                failures.push("(d) forced error missing standby or REFUSED banner".to_owned());
            }
        }

        assert!(
            failures.is_empty(),
            "active-seat-less draws leaked private data:\n{}",
            failures.join("\n---\n")
        );
    }

    #[test]
    fn season_leak_assertion_catches_clipped_mandate_unrealized_shock_and_state_digest_plants() {
        let vp = ViewportSize::new(100, 30);
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 1]);
        let (session, _, _) =
            build_explicit_sessions(&ring, TableId(81_109), &[0, 1], deal_seed, [0x77; 32], 59);
        let mandates = vec![
            build_mandate_leak_spec(&league_core::PrivateMandate {
                kind: MandateKind::MinProjectEquity { target: 24_225 },
                bonus_equity: 7_250,
            }),
            build_mandate_leak_spec(&league_core::PrivateMandate {
                kind: MandateKind::MinRefinedVariety {
                    distinct_goods: 2,
                    min_each: 1_500,
                },
                bonus_equity: 4_500,
            }),
        ];
        let _ = session.turn();

        // 1. Clipped mandate plant in 24-col drawer at 100x30 (`>=24225` clips to `>=242`).
        let clipped_view = SeatScreenView {
            layout: league_seat_types::ScreenLayout::layout_for_viewport(vp),
            zones: vec![
                ViewZonePanel {
                    zone: ViewZoneId::HeaderBar,
                    panel: ViewPanel {
                        title: Some(ViewLabel::plain("Header".to_owned())),
                        bordered: true,
                        ..ViewPanel::default()
                    },
                },
                ViewZonePanel {
                    zone: ViewZoneId::PublicLedger,
                    panel: ViewPanel {
                        title: Some(ViewLabel::plain("Ledger".to_owned())),
                        bordered: true,
                        ..ViewPanel::default()
                    },
                },
                ViewZonePanel {
                    zone: ViewZoneId::CenterTabs,
                    panel: ViewPanel {
                        title: Some(ViewLabel::plain("Center".to_owned())),
                        bordered: true,
                        ..ViewPanel::default()
                    },
                },
                ViewZonePanel {
                    zone: ViewZoneId::PrivateDrawer,
                    panel: ViewPanel {
                        title: Some(ViewLabel::plain(
                            "Seat 0 Private Vault & Diagnostics".to_owned(),
                        )),
                        bordered: true,
                        alignment: ViewAlign::Left,
                        rows: vec![
                            ViewRow::from_plain("Private Mandate:".to_owned()),
                            ViewRow::from_plain("  MinProjectEquity >=24225".to_owned()),
                        ],
                        ..ViewPanel::default()
                    },
                },
            ],
            status_line: Some(ViewStatusLine::default()),
            modal: None,
        };
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &clipped_view)),
            "draw clipped mandate",
        );
        let clipped_buf = screen_text(&terminal);
        assert!(clipped_buf.contains("MinProjectEquity >=242"));
        assert!(!clipped_buf.contains("MinProjectEquity >=24225"));

        // Verify buffer-only check catches the clipped prefix even with view_text empty.
        let err_mandate = must_err(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 1,
                    active_seat: Some(1),
                    view_text: String::new(),
                    buffer_text: clipped_buf,
                }],
                &mandates,
                &[],
                &[],
                &[],
            ),
            "clipped mandate plant must fail",
        );
        assert_eq!(
            err_mandate,
            "Turn 1 seat Some(1) buffer leaked seat 0's clipped mandate `MinProjectEquity >=242`"
        );

        // 2. Unrealized shock magnitude plant (`6002bps` and `60.02%` before realize_turn = 5).
        let err_shock = must_err(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 1,
                    active_seat: Some(0),
                    view_text: "Shock 6002bps".to_owned(),
                    buffer_text: "Shock 6002bps".to_owned(),
                }],
                &mandates,
                &[],
                &[],
                &[(5, 3, 6_002)],
            ),
            "unrealized shock plant must fail",
        );
        assert_eq!(
            err_shock,
            "Turn 1 seat Some(0) leaked unrealized shock magnitude `6002bps` (realizes T5)"
        );

        let err_shock_pct = must_err(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 1,
                    active_seat: Some(0),
                    view_text: "Shock 60.02%".to_owned(),
                    buffer_text: "Shock 60.02%".to_owned(),
                }],
                &mandates,
                &[],
                &[],
                &[(5, 3, 6_002)],
            ),
            "unrealized shock percentage plant must fail",
        );
        assert_eq!(
            err_shock_pct,
            "Turn 1 seat Some(0) leaked unrealized shock percentage `60.02%` (realizes T5)"
        );

        // Static Closing Window 35.00% caption is NOT flagged as an unrealized 3500 bps shock.
        must_ok(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 24,
                    active_seat: Some(0),
                    view_text: "Closing Window Active: 35.00% roll each Sweep".to_owned(),
                    buffer_text: "Closing Window Active: 35.00% roll each Sweep".to_owned(),
                }],
                &mandates,
                &[],
                &[],
                &[(26, 25, 3_500)],
            ),
            "closing window 35.00% caption must not false-positive",
        );

        // MinActivePartners rendered token (`ActivePartners >= N`) is caught when leaked to rival seat.
        let partner_mandate = vec![build_mandate_leak_spec(&league_core::PrivateMandate {
            kind: MandateKind::MinActivePartners { min_partners: 3 },
            bonus_equity: 3_000,
        })];
        let err_partner = must_err(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 1,
                    active_seat: Some(1),
                    view_text: "ActivePartners >= 3".to_owned(),
                    buffer_text: "ActivePartners >= 3".to_owned(),
                }],
                &partner_mandate,
                &[],
                &[],
                &[],
            ),
            "MinActivePartners rendered token must fail",
        );
        assert!(err_partner.contains("ActivePartners >= 3"));

        // 3. State digest plant (`[0xAB; 32]`) using an 8-hex-character prefix (`abababab`).
        let planted_digest = [0xAB_u8; 32];
        let digest_prefix: String = planted_digest
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(digest_prefix.len(), 8);
        let err_digest = must_err(
            check_season_leaks(
                &[CapturedSeasonDraw {
                    turn: 1,
                    active_seat: Some(0),
                    view_text: format!("digest {digest_prefix}"),
                    buffer_text: format!("digest {digest_prefix}"),
                }],
                &mandates,
                &[],
                &[planted_digest],
                &[],
            ),
            "8-hex state digest prefix plant must fail",
        );
        assert_eq!(
            err_digest,
            "Turn 1 seat Some(0) leaked post_state_digest `abababababababababababababababababababababababababababababababab`"
        );
    }

    #[test]
    fn every_zone_row_is_drawn_or_scrollable_across_supported_viewports_and_seat_counts() {
        fn trimmed_prefix(s: &str, max_chars: usize) -> String {
            s.chars().take(max_chars).collect::<String>()
        }

        for seat_count in [SeatCount::Four, SeatCount::Six] {
            let ring = dev_ring_table_for_seats(1, seat_count);
            for (w, h) in [(80_u16, 24_u16), (99, 30), (100, 29), (100, 30)] {
                let mut session = must_ok(
                    TuiHostSession::from_ring_table(&ring, TableId(81_110), &[0], 61),
                    "session",
                );
                let vp = ViewportSize::new(w, h);
                let mut terminal = must_ok(Terminal::new(TestBackend::new(w, h)), "tb");
                // Run a What-If first so Tab 3 includes caveat + preview rows too.
                must_ok(session.handle_key_event(key('p'), vp), "seed what-if");
                must_ok(session.handle_key_event(key('1'), vp), "back to tab 1");

                let wide = w >= 100 && h >= 30;
                let inner_w_ledger = if wide {
                    ((usize::from(w) * 30) / 100).saturating_sub(3)
                } else {
                    usize::from(w).saturating_sub(2)
                };
                let inner_w_center = if wide {
                    ((usize::from(w) * 44) / 100).saturating_sub(3)
                } else {
                    usize::from(w).saturating_sub(2)
                };
                let inner_w_drawer = if wide {
                    ((usize::from(w) * 26) / 100).saturating_sub(3)
                } else {
                    usize::from(w).saturating_sub(2)
                };

                // HeaderBar and StatusLine must appear in full without scrolling.
                let view0 = must_ok(session.build_current_view(vp), "view0");
                must_ok(terminal.draw(|f| draw_screen_view(f, &view0)), "draw view0");
                let buf0 = screen_text(&terminal);
                let hdr = must_some(view0.zone(ViewZoneId::HeaderBar), "HeaderBar");
                for row in &hdr.rows {
                    let prefix =
                        trimmed_prefix(&row.plain_text(), usize::from(w).saturating_sub(2));
                    assert!(
                        buf0.contains(&prefix),
                        "{w}x{h} ({seat_count:?}) missing HeaderBar row `{prefix}`:\n{buf0}"
                    );
                }
                let st = must_some(view0.status_line.as_ref(), "StatusLine");
                for span in &st.left {
                    let prefix = trimmed_prefix(&span.text, usize::from(w));
                    assert!(
                        buf0.contains(&prefix),
                        "{w}x{h} missing StatusLine left `{prefix}`"
                    );
                }
                for span in &st.right {
                    let prefix = trimmed_prefix(&span.text, usize::from(w));
                    assert!(
                        buf0.contains(&prefix),
                        "{w}x{h} missing StatusLine right `{prefix}`"
                    );
                }

                // Focus PublicLedger (1 F6 press from CenterTabs -> PrivateDrawer, 2 -> PublicLedger).
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                    "f6->drawer",
                );
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                    "f6->ledger",
                );
                let ledger_panel =
                    must_some(view0.zone(ViewZoneId::PublicLedger), "PublicLedger").clone();
                let ledger_total = ledger_panel
                    .scroll
                    .map_or(ledger_panel.rows.len(), |s| s.total);
                let mut ledger_combined = String::new();
                for _ in 0..=ledger_total {
                    must_ok(
                        terminal.draw(|f| must_ok(session.render_current_frame(f), "draw ledger")),
                        "draw ledger",
                    );
                    ledger_combined.push_str(&screen_text(&terminal));
                    ledger_combined.push('\n');
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Down), vp),
                        "scroll ledger down",
                    );
                }
                for s_idx in 0..usize::from(session.seat_count()) {
                    assert!(
                        ledger_combined.contains(&format!("S{s_idx}")),
                        "{w}x{h} ({seat_count:?}) PublicLedger unreachable seat row S{s_idx}"
                    );
                }
                for row in &ledger_panel.rows {
                    let prefix = trimmed_prefix(&row.plain_text(), inner_w_ledger.min(24));
                    if !prefix.trim().is_empty() {
                        assert!(
                            ledger_combined.contains(&prefix),
                            "{w}x{h} ({seat_count:?}) PublicLedger unreachable row `{prefix}`"
                        );
                    }
                }
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Home), vp),
                    "ledger home",
                );

                // Focus PrivateDrawer (2 F6 presses from PublicLedger -> CenterTabs -> PrivateDrawer).
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                    "f6->center",
                );
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                    "f6->drawer",
                );
                let drawer_panel =
                    must_some(view0.zone(ViewZoneId::PrivateDrawer), "PrivateDrawer").clone();
                let drawer_total = drawer_panel
                    .scroll
                    .map_or(drawer_panel.rows.len(), |s| s.total);
                let mut drawer_combined = String::new();
                for _ in 0..=drawer_total {
                    must_ok(
                        terminal.draw(|f| must_ok(session.render_current_frame(f), "draw drawer")),
                        "draw drawer",
                    );
                    drawer_combined.push_str(&screen_text(&terminal));
                    drawer_combined.push('\n');
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Down), vp),
                        "scroll drawer down",
                    );
                }
                for row in &drawer_panel.rows {
                    let prefix = trimmed_prefix(&row.plain_text(), inner_w_drawer.min(20));
                    if !prefix.trim().is_empty() {
                        assert!(
                            drawer_combined.contains(&prefix),
                            "{w}x{h} ({seat_count:?}) PrivateDrawer unreachable row `{prefix}`"
                        );
                    }
                }
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Home), vp),
                    "drawer home",
                );

                // Focus CenterTabs and verify Tabs 1, 2, 3, 4 rows are all reachable by scroll.
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                    "f6->center",
                );
                for tab_char in ['1', '2', '3', '4'] {
                    must_ok(session.handle_key_event(key(tab_char), vp), "switch tab");
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Home), vp),
                        "tab home",
                    );
                    let tab_view = must_ok(session.build_current_view(vp), "tab view");
                    let tab_panel =
                        must_some(tab_view.zone(ViewZoneId::CenterTabs), "CenterTabs").clone();
                    let tab_total = tab_panel.scroll.map_or(tab_panel.rows.len(), |s| s.total);
                    let mut tab_combined = String::new();
                    for _ in 0..=(tab_total + 4) {
                        must_ok(
                            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw tab")),
                            "draw tab",
                        );
                        tab_combined.push_str(&screen_text(&terminal));
                        tab_combined.push('\n');
                        must_ok(
                            session.handle_key_event(key_code(SeatKeyCode::Down), vp),
                            "scroll tab down",
                        );
                    }
                    for row in &tab_panel.rows {
                        let raw = row.plain_text();
                        let trimmed = raw
                            .strip_prefix("> ")
                            .or_else(|| raw.strip_prefix("  "))
                            .unwrap_or(&raw);
                        let prefix =
                            trimmed_prefix(trimmed, inner_w_center.saturating_sub(2).min(26));
                        if !prefix.trim().is_empty() {
                            assert!(
                                tab_combined.contains(&prefix),
                                "{w}x{h} ({seat_count:?}) CenterTab {tab_char} unreachable row `{prefix}`"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn shift_l_does_not_lock_and_handoff_while_ctrl_l_does() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_106), &[0, 1], 63),
            "2-human",
        );
        let vp = ViewportSize::new(100, 30);
        must_ok(
            session.handle_key_event(
                SeatKeyEvent::new(
                    SeatKeyCode::Char('L'),
                    SeatKeyModifiers {
                        ctrl: false,
                        alt: false,
                        shift: true,
                    },
                ),
                vp,
            ),
            "Shift-L",
        );
        assert!(
            !session.is_curtain_open(),
            "Shift-L alone must not lock and open the Curtain"
        );
        must_ok(session.handle_key_event(ctrl_key('l'), vp), "Ctrl-L");
        assert!(
            session.is_curtain_open(),
            "Ctrl-L must lock and open the Curtain"
        );
    }

    #[test]
    fn intents_with_mismatched_extra_payloads_are_refused_with_zero_state_change() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_107), &[0, 1], 65),
            "2-human",
        );
        let obs_before = must_ok(session.build_all_seat_observations(), "obs before");
        let ui0_before = must_some(session.seat_ui_state(Seat(0)), "ui0 before").clone();
        let ui1_before = must_some(session.seat_ui_state(Seat(1)), "ui1 before").clone();
        let b0_before = must_some(session.pending_bundle(Seat(0)), "b0 before").clone();
        let b1_before = must_some(session.pending_bundle(Seat(1)), "b1 before").clone();
        let errs_before = session.last_errors.clone();

        let dummy_action = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(1),
                amount: 100,
                price_per_unit_cred: 1_000,
                domain_id: None,
                is_hybrid: false,
            },
        };
        let dummy_bundle = BundleDraftAction::SetDebtRepaymentCred(100);
        let dummy_what_if = HumanWhatIfRequest {
            seat: 0,
            market_actions: Vec::new(),
            cancel_lock_at: None,
            bundle: SealedOrderBundle::default(),
            tie_mode: PreviewTieMode::NeutralSeed,
            assumptions: league_core::CounterpartyAssumptions::default(),
        };

        let bad_intents = vec![
            SeatIntent {
                kind: SeatIntentKind::SubmitMarketAction,
                market_action: Some(dummy_action.clone()),
                bundle_action: Some(dummy_bundle.clone()),
                what_if: None,
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::SubmitMarketAction,
                market_action: Some(dummy_action.clone()),
                bundle_action: None,
                what_if: Some(dummy_what_if.clone()),
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::UpdateBundle,
                market_action: Some(dummy_action.clone()),
                bundle_action: Some(dummy_bundle.clone()),
                what_if: None,
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::RequestWhatIf,
                market_action: None,
                bundle_action: Some(dummy_bundle.clone()),
                what_if: Some(dummy_what_if.clone()),
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::LockAndHandOff,
                market_action: Some(dummy_action.clone()),
                bundle_action: None,
                what_if: None,
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::OpenChronicleModal,
                market_action: None,
                bundle_action: Some(dummy_bundle),
                what_if: None,
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::CloseChronicleModal,
                market_action: None,
                bundle_action: None,
                what_if: Some(dummy_what_if),
                whisper: None,
            },
            SeatIntent {
                kind: SeatIntentKind::Quit,
                market_action: Some(dummy_action),
                bundle_action: None,
                what_if: None,
                whisper: None,
            },
        ];

        for intent in bad_intents {
            let err = must_err(
                session.apply_seat_intent(Seat(0), intent),
                "intent with extra payload must fail",
            );
            assert_eq!(err.code, "UNEXPECTED_INTENT_PAYLOAD");
        }

        assert_eq!(
            must_ok(session.build_all_seat_observations(), "obs after"),
            obs_before
        );
        assert_eq!(
            must_some(session.seat_ui_state(Seat(0)), "ui0 after"),
            &ui0_before
        );
        assert_eq!(
            must_some(session.seat_ui_state(Seat(1)), "ui1 after"),
            &ui1_before
        );
        assert_eq!(
            must_some(session.pending_bundle(Seat(0)), "b0 after"),
            &b0_before
        );
        assert_eq!(
            must_some(session.pending_bundle(Seat(1)), "b1 after"),
            &b1_before
        );
        assert_eq!(session.last_errors, errs_before);
        assert!(!session.is_curtain_open());
        assert!(!session.quit_requested());
    }

    #[test]
    fn refusal_banner_is_visible_and_scrubbed_at_80x24_100x30_and_120x40() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_108), &[0], 67),
            "1-human",
        );
        session.record_scrubbed_host_error(
            "HOST_ERR",
            "leaked sEd7N5k8mQp2rT9vW3xY6zA4bC1d sk-proj-secret123",
        );
        for (w, h) in [(80_u16, 24_u16), (100, 30), (120, 40)] {
            let mut terminal = must_ok(Terminal::new(TestBackend::new(w, h)), "tb");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw banner")),
                "draw banner",
            );
            let txt = screen_text(&terminal);
            assert!(
                txt.contains("REFUSED [HOST_ERR]:"),
                "refusal banner missing at {w}x{h}:\n{txt}"
            );
            assert!(txt.contains("[REDACTED]"), "missing scrub at {w}x{h}");
            assert!(!txt.contains("sEd7N5k8mQp2rT9vW3xY6zA4bC1d"));
            assert!(!txt.contains("sk-proj-secret123"));
        }
    }

    fn format_expected_ledger_cells(
        st: &league_seat_types::SeatState,
        w: u16,
        h: u16,
    ) -> (String, String, &'static str, String) {
        let tier = match st.credit_tier {
            league_seat_types::CreditTier::Aaa => "Aaa",
            league_seat_types::CreditTier::Bbb => "Bbb",
            league_seat_types::CreditTier::B => "B",
            league_seat_types::CreditTier::D => "D",
        };
        let format_units = |v: i64, max_chars: usize| -> String {
            let exact = v.to_string();
            if exact.chars().count() <= max_chars {
                return exact;
            }
            let neg = v < 0;
            let abs = v.unsigned_abs();
            let sign = if neg { "-" } else { "" };
            for (div, suffix) in [
                (1_000_000_000_u64, 'B'),
                (1_000_000_u64, 'M'),
                (1_000_u64, 'k'),
            ] {
                if abs < div {
                    continue;
                }
                let whole = abs / div;
                let rem = abs % div;
                let tenths = (rem * 10) / div;
                let mut cands = Vec::new();
                if rem == 0 {
                    cands.push(format!("{sign}{whole}{suffix}"));
                } else {
                    if rem * 10 == tenths * div {
                        cands.push(format!("{sign}{whole}.{tenths}{suffix}"));
                    } else {
                        cands.push(format!("{sign}{whole}.{tenths}{suffix}+"));
                    }
                    cands.push(format!("{sign}{whole}{suffix}+"));
                    cands.push(format!("{sign}{whole}{suffix}"));
                }
                for cand in cands {
                    if cand.chars().count() <= max_chars {
                        return cand;
                    }
                }
            }
            exact
        };
        let (cw, dw, tw) = if w >= 100 && h >= 30 {
            if ((usize::from(w) * 30) / 100).saturating_sub(2) >= 34 {
                (7, 6, 9)
            } else {
                (6, 4, 9)
            }
        } else {
            (8, 7, 9)
        };
        let cred = format_units(st.cred, cw);
        let debt = format_units(st.cred_debt, dw);
        let raw_tar = format!("{}/{}", st.raw_tariff_bps, st.refined_tariff_bps);
        let tar = if raw_tar.chars().count() <= tw {
            raw_tar
        } else {
            let side = (tw - 1) / 2;
            format!(
                "{}/{}",
                format_units(i64::from(st.raw_tariff_bps), side),
                format_units(i64::from(st.refined_tariff_bps), side)
            )
        };
        (cred, debt, tier, tar)
    }

    fn extract_ledger_cells_from_buffer(
        buf: &ratatui::buffer::Buffer,
        w: u16,
        h: u16,
    ) -> std::collections::BTreeMap<u8, (String, String, String, String)> {
        let cell_str = |y: u16, x_start: usize, x_end: usize| -> String {
            (x_start..x_end)
                .map(|x| buf[(u16::try_from(x).unwrap_or(0), y)].symbol())
                .collect::<String>()
                .trim()
                .to_owned()
        };
        let (hdr_seat, hdr_tier, hdr_tar, seat_c, cred_c, debt_c, tier_c, tar_c) =
            if w >= 100 && h >= 30 {
                let inner_w = ((usize::from(w) * 30) / 100).saturating_sub(2);
                if inner_w >= 34 {
                    (
                        "Seat",
                        "Tier",
                        "Tar(R/M)",
                        (1usize, 5usize),
                        (6, 13),
                        (14, 20),
                        (21, 25),
                        (26, 35),
                    )
                } else {
                    (
                        "St",
                        "Tr",
                        "TarR/M",
                        (1usize, 3usize),
                        (4, 10),
                        (11, 15),
                        (16, 19),
                        (20, 29),
                    )
                }
            } else {
                (
                    "Seat",
                    "Tier",
                    "Tar(R/M)",
                    (1usize, 5usize),
                    (11, 19),
                    (20, 27),
                    (28, 32),
                    (41, 50),
                )
            };

        let hdr_y = (0..h)
            .find(|&y| {
                cell_str(y, seat_c.0, seat_c.1) == hdr_seat
                    && cell_str(y, cred_c.0, cred_c.1) == "CRED"
                    && cell_str(y, debt_c.0, debt_c.1) == "Debt"
                    && cell_str(y, tier_c.0, tier_c.1) == hdr_tier
                    && cell_str(y, tar_c.0, tar_c.1) == hdr_tar
            })
            .unwrap_or_else(|| {
                panic!(
                    "{w}x{h}: ledger column headers `{hdr_seat}|CRED|Debt|{hdr_tier}|{hdr_tar}` missing at expected x-ranges"
                )
            });

        let mut out = std::collections::BTreeMap::new();
        for y in (hdr_y + 1)..h {
            let s_txt = cell_str(y, seat_c.0, seat_c.1);
            let Some(rest) = s_txt.strip_prefix('S') else {
                break;
            };
            let Ok(seat_idx) = rest.parse::<u8>() else {
                break;
            };
            out.insert(
                seat_idx,
                (
                    cell_str(y, cred_c.0, cred_c.1),
                    cell_str(y, debt_c.0, debt_c.1),
                    cell_str(y, tier_c.0, tier_c.1),
                    cell_str(y, tar_c.0, tar_c.1),
                ),
            );
        }
        out
    }

    #[test]
    fn public_ledger_cells_show_whole_or_abbreviated_values_at_80x24_100x30_and_120x40() {
        for seat_count in [SeatCount::Four, SeatCount::Six] {
            let ring = dev_ring_table_for_seats(1, seat_count);
            let mut session = must_ok(
                TuiHostSession::from_ring_table(&ring, TableId(81_201), &[0], 71),
                "session",
            );
            // Drive one market trade + Turn 1 sweep so credits, tariffs, and potentially debt
            // reflect realistic non-zero figures across all seats.
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), ViewportSize::new(100, 30)),
                "submit default offer",
            );
            must_ok(
                session.handle_key_event(ctrl_key('l'), ViewportSize::new(100, 30)),
                "lock T1 pass A",
            );
            unlock_curtain_and_capture(
                &mut session,
                &mut must_ok(Terminal::new(TestBackend::new(100, 30)), "tb"),
                ViewportSize::new(100, 30),
                &mut Vec::new(),
            );
            must_ok(
                session.handle_key_event(ctrl_key('l'), ViewportSize::new(100, 30)),
                "lock T1 pass B",
            );
            unlock_curtain_and_capture(
                &mut session,
                &mut must_ok(Terminal::new(TestBackend::new(100, 30)), "tb"),
                ViewportSize::new(100, 30),
                &mut Vec::new(),
            );

            let obs = must_ok(session.build_seat_observation(Seat(0)), "seat 0 obs");
            let mut seat0_100x30_row = None;
            for (w, h) in [(80_u16, 24_u16), (100, 30), (120, 40)] {
                let vp = ViewportSize::new(w, h);
                let mut terminal = must_ok(Terminal::new(TestBackend::new(w, h)), "tb");
                let mut extracted_cells = std::collections::BTreeMap::new();
                if w >= 100 && h >= 30 {
                    must_ok(
                        terminal.draw(|f| must_ok(session.render_current_frame(f), "draw wide")),
                        "draw wide",
                    );
                    let wide_txt = screen_text(&terminal);
                    if (w, h) == (100, 30) && seat_count == SeatCount::Four {
                        seat0_100x30_row = wide_txt
                            .lines()
                            .find(|l| l.contains("S0 ") && (l.contains("Aaa") || l.contains("Bbb")))
                            .map(|l| l.trim().to_owned());
                    }
                    extracted_cells.extend(extract_ledger_cells_from_buffer(
                        terminal.backend().buffer(),
                        w,
                        h,
                    ));
                } else {
                    // At 80x24 StackedFallback the PublicLedger pane shows 2 table rows per scroll
                    // step; focus PublicLedger (F6 x 2) and scroll through every seat row.
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                        "f6 1",
                    );
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                        "f6 2",
                    );
                    for _ in 0..obs.seats.len() {
                        must_ok(
                            terminal
                                .draw(|f| must_ok(session.render_current_frame(f), "draw 80x24")),
                            "draw 80x24",
                        );
                        extracted_cells.extend(extract_ledger_cells_from_buffer(
                            terminal.backend().buffer(),
                            w,
                            h,
                        ));
                        must_ok(
                            session.handle_key_event(key_code(SeatKeyCode::Down), vp),
                            "scroll ledger down",
                        );
                    }
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Home), vp),
                        "home",
                    );
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::F(6)), vp),
                        "f6 back",
                    );
                }

                for st in &obs.seats {
                    let (exp_cred, exp_debt, exp_tier, exp_tar) =
                        format_expected_ledger_cells(st, w, h);
                    let (got_cred, got_debt, got_tier, got_tar) =
                        extracted_cells.get(&st.seat).unwrap_or_else(|| {
                            panic!(
                                "{w}x{h} ({seat_count:?}) missing ledger cell row for S{}",
                                st.seat
                            )
                        });
                    assert_eq!(
                        got_cred, &exp_cred,
                        "{w}x{h} ({seat_count:?}) S{} CRED cell mismatch",
                        st.seat
                    );
                    assert_eq!(
                        got_debt, &exp_debt,
                        "{w}x{h} ({seat_count:?}) S{} Debt cell mismatch",
                        st.seat
                    );
                    assert_eq!(
                        got_tier, exp_tier,
                        "{w}x{h} ({seat_count:?}) S{} Tier cell mismatch",
                        st.seat
                    );
                    assert_eq!(
                        got_tar, &exp_tar,
                        "{w}x{h} ({seat_count:?}) S{} Tariff cell mismatch",
                        st.seat
                    );
                }
            }
            if seat_count == SeatCount::Four {
                let captured_row = must_some(seat0_100x30_row, "seat 0 100x30 row");
                eprintln!("VERIFIED_100X30_SEAT0_ROW={captured_row}");
            }
        }

        // Explicitly verify exact 15000 credits and 1245/708 tariff cells from the card brief at
        // 80x24, 100x30, and 120x40 (even when tariffs/balances sit right on column limits).
        let ring = dev_ring_table(1);
        let session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_202), &[0], 73),
            "ring session",
        );
        let mut obs = must_ok(session.build_seat_observation(Seat(0)), "obs");
        obs.seats[0].cred = 15_000;
        obs.seats[0].cred_debt = 2_450;
        obs.seats[0].raw_tariff_bps = 1_245;
        obs.seats[0].refined_tariff_bps = 708;
        obs.seats[1].cred = 1_500_000;
        obs.seats[1].cred_debt = 15_000;
        obs.seats[1].raw_tariff_bps = 500;
        obs.seats[1].refined_tariff_bps = 250;
        let state = SeatUiState::new();
        for (w, h) in [(80_u16, 24_u16), (100, 30), (120, 40)] {
            let vp = ViewportSize::new(w, h);
            let view =
                league_seat_ui::render_turn_screen(&obs, &state, PassKind::SubPassA, None, vp);
            let mut terminal = must_ok(Terminal::new(TestBackend::new(w, h)), "tb");
            must_ok(
                terminal.draw(|f| draw_screen_view(f, &view)),
                "draw synthetic",
            );
            let cells = extract_ledger_cells_from_buffer(terminal.backend().buffer(), w, h);
            let (s0_cred, s0_debt, _, s0_tar) = cells
                .get(&0)
                .unwrap_or_else(|| panic!("{w}x{h} missing synthetic S0 cells"));
            let (s1_cred, s1_debt, _, s1_tar) = cells
                .get(&1)
                .unwrap_or_else(|| panic!("{w}x{h} missing synthetic S1 cells"));
            assert_eq!(s0_cred, "15000", "{w}x{h} S0 CRED cell");
            assert_eq!(s0_debt, "2450", "{w}x{h} S0 Debt cell");
            assert_eq!(s0_tar, "1245/708", "{w}x{h} S0 Tariff cell");
            assert!(
                s1_cred == "1500k" || s1_cred == "1.5M" || s1_cred == "1500000",
                "{w}x{h} S1 CRED cell must show 1.5M whole or unambiguous abbreviation, got `{s1_cred}`"
            );
            assert!(
                s1_debt == "15k" || s1_debt == "15000",
                "{w}x{h} S1 Debt cell must show 15000 whole or `15k`, got `{s1_debt}`"
            );
            assert_eq!(s1_tar, "500/250", "{w}x{h} S1 Tariff cell");
        }
    }

    #[test]
    fn halted_session_shows_accurate_standby_notes_refuses_wedged_save_and_from_host_surfaces_bot_errors()
     {
        let vp = ViewportSize::new(100, 30);
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut session, _, _) =
            build_explicit_sessions(&ring, TableId(81_203), &[0], deal_seed, [0x77; 32], 75);
        must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock A");
        unlock_curtain_and_capture(
            &mut session,
            &mut must_ok(Terminal::new(TestBackend::new(100, 30)), "tb"),
            vp,
            &mut Vec::new(),
        );
        session.pending_bundles[0].contract_deliveries.push(
            league_seat_types::ContractDeliveryOrder {
                counterparty: 99,
                good: AssetId::Raw(0),
                gross_amount: 100,
                domain_id: None,
                dual_escrow_id: None,
            },
        );
        let lock_err = must_err(
            session.handle_key_event(ctrl_key('l'), vp),
            "wedging session via invalid delivery counterparty",
        );
        assert!(!lock_err.code.is_empty());
        assert!(session.is_wedged());

        let standby = must_ok(session.build_current_view(vp), "wedged standby");
        let txt = standby.plain_text();
        assert!(
            !txt.contains("bots or sweep idle"),
            "halted session must not show misleading idle standby note:\n{txt}"
        );
        assert!(
            txt.contains("Pass advance failed") && txt.contains("REFUSED ["),
            "halted session must describe error standby truthfully:\n{txt}"
        );

        let dir = std::env::temp_dir().join(format!("ml_wedged_save_{}", std::process::id()));
        let save_path = dir.join("wedged.save.json");
        let seal_path = dir.join("wedged.seal");
        let save_err = must_err(
            session.write_save_and_seal(&save_path, &seal_path),
            "wedged session must refuse save",
        );
        assert_eq!(save_err.code, "SESSION_WEDGED");
        assert!(!save_path.exists());
        assert!(!seal_path.exists());

        // `TuiHostSession::from_host` propagates bot-advance / host startup errors scrubbed instead
        // of silently discarding with `let _ =`.
        let ring2 = dev_ring_table(1);
        let (spec, _, deal, eval_seed) =
            league_gen::ring_table_to_table_spec(&ring2, TableId(81_204), &[1])
                .unwrap_or_else(|e| panic!("ring spec: {e}"));
        let bad_host = ClubHost::new(spec, ring2.seed, deal, eval_seed, 77)
            .unwrap_or_else(|e| panic!("bad_host: {e}"));
        let err_from_host = must_err(
            TuiHostSession::from_host_with_extra_bot_action(
                bad_host,
                None,
                false,
                Some(MarketAction::CancelOffer {
                    seat: 0,
                    offer_id: 999_999,
                }),
            ),
            "from_host must preserve bot/host advance error",
        );
        assert_eq!(err_from_host.code, "UNKNOWN_OBJECT");
    }

    #[test]
    fn failed_autosave_halts_and_reports_save_path_and_error_code() {
        let dir = std::env::temp_dir().join(format!("ml_autosave_fail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
        let not_a_dir = dir.join("unwritable_parent_file");
        std::fs::write(&not_a_dir, b"blocking file").unwrap_or_else(|e| panic!("write file: {e}"));
        let bad_save = not_a_dir.join("club-81205.save.json");
        let bad_seal = not_a_dir.join("club-81205.seal");

        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_205), &[0], 79),
            "autosave fail session",
        );
        session.enable_autosave(bad_save.clone(), bad_seal);

        let err = must_err(
            session.handle_key_event(ctrl_key('l'), ViewportSize::new(100, 30)),
            "unwritable autosave target must fail and wedge session",
        );
        assert!(session.is_wedged(), "failed autosave must wedge session");
        assert!(
            !session.is_curtain_open(),
            "failed autosave must exit Curtain to halt screen"
        );
        assert!(
            err.message.contains("Autosave failed") && err.message.contains("club-81205.save.json"),
            "error must name autosave failure and path: {:?}",
            err
        );

        for (w, h) in [(80_u16, 24_u16), (100, 30)] {
            let mut terminal = must_ok(Terminal::new(TestBackend::new(w, h)), "tb");
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw autosave halt")),
                "draw autosave halt",
            );
            let txt = screen_text(&terminal);
            assert!(
                txt.contains("Autosave failed") && txt.contains(err.code),
                "{w}x{h} halt screen must say Autosave failed and error code:\n{txt}"
            );
            assert!(
                txt.contains("club-81205.save.json"),
                "{w}x{h} halt screen must include save path:\n{txt}"
            );
            assert!(
                !txt.contains("Pass advance failed"),
                "{w}x{h} halt screen must not misreport save failure as pass advance failure:\n{txt}"
            );
        }

        // Pressing `q` on the autosave halt screen works immediately (not blocked by dead time).
        must_ok(
            session.handle_key_event(key('q'), ViewportSize::new(100, 30)),
            "q quits halted autosave screen",
        );
        assert!(session.quit_requested());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mid_turn_save_and_resume_at_curtains_matches_uninterrupted_receipts_keeps_secrets_in_seal_and_wipes_seal()
     {
        let vp = ViewportSize::new(100, 30);
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 1, 2]);
        let mut salts: Vec<RevealSalt> = (0..ring.seat_count.as_u8())
            .map(|i| RevealSalt([0x31_u8.wrapping_add(i); 32]))
            .collect();
        salts[0] = RevealSalt([0xC7; 32]);
        let seed_eval = must_ok(SealedEvalSeed::try_from_bytes([0x61; 32]), "eval seed");
        let (spec, cmap, deal, eval_seed) = ring_table_to_table_spec_with_explicit_entropy(
            &ring,
            TableId(81_401),
            &[0, 1, 2],
            deal_seed,
            &salts,
            seed_eval,
        )
        .unwrap_or_else(|e| panic!("ring spec: {e}"));
        let baseline_mandate0 = deal.seat_reveals[0].mandate;

        // Also build an alternate deal on the exact same TableId + mandate deck that assigns Seat 0
        // a different PrivateMandate, so we can verify `.save.json` is byte-identical across deals.
        let mut alt_seed_opt = None;
        for byte_seed in 2_u8..=255 {
            let cand_seed = [byte_seed; 32];
            if let Ok((_, _, cand_deal, _)) = ring_table_to_table_spec_with_explicit_entropy(
                &ring,
                TableId(81_401),
                &[0, 1, 2],
                cand_seed,
                &salts,
                eval_seed.clone(),
            ) && cand_deal.seat_reveals[0].mandate != baseline_mandate0
            {
                alt_seed_opt = Some(cand_seed);
                break;
            }
        }
        let alt_deal_seed = must_some(alt_seed_opt, "distinct alternate deal_seed");
        let (alt_spec, _, alt_deal, alt_eval_seed) =
            ring_table_to_table_spec_with_explicit_entropy(
                &ring,
                TableId(81_401),
                &[0, 1, 2],
                alt_deal_seed,
                &salts,
                eval_seed.clone(),
            )
            .unwrap_or_else(|e| panic!("alt ring spec: {e}"));

        // 1. Baseline uninterrupted run across 3 human seats + 1 bot (`Seat(3)`).
        let mut baseline = must_ok(
            TuiHostSession::from_explicit_setup(
                spec.clone(),
                ring.seed,
                Some(cmap.to_display_map()),
                deal.clone(),
                eval_seed.clone(),
                83,
            ),
            "baseline",
        );
        let mut term = must_ok(Terminal::new(TestBackend::new(100, 30)), "tb");

        // Sub-Pass A Seat 0 -> post default offer + private note -> Lock -> Seat 1 -> Lock -> Seat 2 Curtain.
        type_text_in_mode(&mut baseline, 'n', "NOTE_S0_SECRET_771", vp);
        must_ok(
            baseline.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "baseline s0 offer",
        );
        must_ok(
            baseline.handle_key_event(ctrl_key('l'), vp),
            "baseline s0 lock",
        );
        unlock_curtain_and_capture(&mut baseline, &mut term, vp, &mut Vec::new());
        must_ok(
            baseline.handle_key_event(ctrl_key('l'), vp),
            "baseline s1 lock",
        );
        unlock_curtain_and_capture(&mut baseline, &mut term, vp, &mut Vec::new());
        must_ok(
            baseline.handle_key_event(ctrl_key('l'), vp),
            "baseline s2 lock",
        );
        // Now at Turn 1 Sub-Pass B Seat 0 Curtain.
        unlock_curtain_and_capture(&mut baseline, &mut term, vp, &mut Vec::new());
        assert_eq!(baseline.pass(), PassKind::SubPassB);
        assert_eq!(baseline.active_human_seat(), Some(Seat(0)));
        must_ok(
            baseline.apply_seat_intent(
                Seat(0),
                SeatIntent::update_bundle(BundleDraftAction::SetDebtRepaymentCred(731)),
            ),
            "baseline s0 debt bundle",
        );
        must_ok(
            baseline.handle_key_event(ctrl_key('l'), vp),
            "baseline s0 lock B",
        );
        // Now at Turn 1 Sub-Pass B Seat 1 Curtain -> unlock & finish rest of season cleanly.
        while baseline.phase() == TurnPhase::TalkAndMarket {
            unlock_curtain_and_capture(&mut baseline, &mut term, vp, &mut Vec::new());
            if baseline.active_human_seat().is_some() {
                must_ok(
                    baseline.handle_key_event(ctrl_key('l'), vp),
                    "baseline lock",
                );
            }
        }
        assert_eq!(baseline.phase(), TurnPhase::AwaitingMandateReveal);
        let baseline_receipt_bytes: Vec<Vec<u8>> = baseline
            .public_receipts()
            .iter()
            .map(|r| must_ok(r.to_json_string(), "baseline receipt json").into_bytes())
            .collect();

        // 2. Paused run: enable autosave, pause at Sub-Pass A Seat 2 Curtain, resume, then pause at
        // Sub-Pass B Seat 1 Curtain, resume, and drive to season close.
        let dir = std::env::temp_dir().join(format!("ml_partB2a_resume_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save_path = dir.join("club-81401.save.json");
        let seal_path = dir.join("club-81401.seal");

        let mut run1 = must_ok(
            TuiHostSession::from_explicit_setup(
                spec.clone(),
                ring.seed,
                Some(cmap.to_display_map()),
                deal.clone(),
                eval_seed,
                83,
            ),
            "run1",
        );
        run1.enable_autosave(save_path.clone(), seal_path.clone());
        type_text_in_mode(&mut run1, 'n', "NOTE_S0_SECRET_771", vp);
        must_ok(
            run1.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "run1 s0 offer",
        );
        must_ok(run1.handle_key_event(ctrl_key('l'), vp), "run1 s0 lock A");
        unlock_curtain_and_capture(&mut run1, &mut term, vp, &mut Vec::new());
        must_ok(run1.handle_key_event(ctrl_key('l'), vp), "run1 s1 lock A");
        // Paused right at Sub-Pass A Seat 2 Curtain (`pass_offset == 2`).
        assert!(run1.is_curtain_open());
        assert_eq!(run1.pass(), PassKind::SubPassA);
        assert!(save_path.exists() && seal_path.exists());

        let save1_txt =
            std::fs::read_to_string(&save_path).unwrap_or_else(|e| panic!("read save1: {e}"));
        let seal1_txt =
            std::fs::read_to_string(&seal_path).unwrap_or_else(|e| panic!("read seal1: {e}"));
        assert!(!save1_txt.contains("NOTE_S0_SECRET_771"));
        assert!(seal1_txt.contains("NOTE_S0_SECRET_771"));

        // Verify the alternate mandate deal on identical public table produces byte-identical `.save.json`
        // before Seat 3 (ClubBot) runs.
        let alt_save = dir.join("club-81401-alt.save.json");
        let alt_seal = dir.join("club-81401-alt.seal");
        let mut alt_run = must_ok(
            TuiHostSession::from_explicit_setup(
                alt_spec,
                ring.seed,
                Some(cmap.to_display_map()),
                alt_deal,
                alt_eval_seed,
                83,
            ),
            "alt_run",
        );
        alt_run.enable_autosave(alt_save.clone(), alt_seal);
        type_text_in_mode(&mut alt_run, 'n', "NOTE_S0_SECRET_771", vp);
        must_ok(
            alt_run.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "alt_run s0 offer",
        );
        must_ok(alt_run.handle_key_event(ctrl_key('l'), vp), "alt s0 lock A");
        unlock_curtain_and_capture(&mut alt_run, &mut term, vp, &mut Vec::new());
        must_ok(alt_run.handle_key_event(ctrl_key('l'), vp), "alt s1 lock A");
        let save1_alt_txt =
            std::fs::read_to_string(&alt_save).unwrap_or_else(|e| panic!("read alt save1: {e}"));
        assert_eq!(
            save1_alt_txt, save1_txt,
            ".save.json must be byte-identical across different dealt mandates on the same table"
        );

        let mut run2 = must_ok(
            TuiHostSession::read_save_and_seal(&save_path, &seal_path, Some(cmap.to_display_map())),
            "resume at Pass A Seat 2 Curtain",
        );
        run2.enable_autosave(save_path.clone(), seal_path.clone());
        assert_eq!(run2.turn(), 1);
        assert_eq!(run2.pass(), PassKind::SubPassA);
        assert!(run2.is_curtain_open());
        unlock_curtain_and_capture(&mut run2, &mut term, vp, &mut Vec::new());
        assert_eq!(run2.active_human_seat(), Some(Seat(2)));
        must_ok(run2.handle_key_event(ctrl_key('l'), vp), "run2 s2 lock A");

        // Now in Sub-Pass B Seat 0 Curtain -> unlock Seat 0 -> verify note replayed + stage 731.
        unlock_curtain_and_capture(&mut run2, &mut term, vp, &mut Vec::new());
        assert_eq!(run2.pass(), PassKind::SubPassB);
        assert_eq!(run2.active_human_seat(), Some(Seat(0)));
        assert_eq!(
            must_some(run2.seat_ui_state(Seat(0)), "s0 ui").notes_draft(),
            "NOTE_S0_SECRET_771",
            "Seat 0 private note must survive hand-offs and save/resume via .seal"
        );
        must_ok(
            run2.apply_seat_intent(
                Seat(0),
                SeatIntent::update_bundle(BundleDraftAction::SetDebtRepaymentCred(731)),
            ),
            "run2 s0 debt bundle",
        );
        must_ok(run2.handle_key_event(ctrl_key('l'), vp), "run2 s0 lock B");
        // Now paused at Sub-Pass B Seat 1 Curtain! Autosave ran when Curtain opened.
        assert_eq!(run2.pass(), PassKind::SubPassB);
        assert!(run2.is_curtain_open());

        let save2_txt =
            std::fs::read_to_string(&save_path).unwrap_or_else(|e| panic!("read save2: {e}"));
        let seal2_txt =
            std::fs::read_to_string(&seal_path).unwrap_or_else(|e| panic!("read seal2: {e}"));
        let s0_mandate = must_some(
            run2.build_seat_observation(Seat(0))
                .ok()
                .and_then(|o| o.own_mandate().copied()),
            "s0 m",
        );
        let s0_mandate_dbg = format!(
            "PrivateMandate {{ kind: {:?}, bonus_equity: {} }}",
            s0_mandate.kind, s0_mandate.bonus_equity
        );
        let kind_json = match s0_mandate.kind {
            MandateKind::MinProjectEquity { target } => {
                format!("{{\"MinProjectEquity\":{{\"target\":{target}}}}}")
            }
            MandateKind::MinRefinedVariety {
                distinct_goods,
                min_each,
            } => format!(
                "{{\"MinRefinedVariety\":{{\"distinct_goods\":{distinct_goods},\"min_each\":{min_each}}}}}"
            ),
            MandateKind::MaintainCleanCredit { min_tier } => {
                format!("{{\"MaintainCleanCredit\":{{\"min_tier\":\"{min_tier:?}\"}}}}")
            }
            MandateKind::MinActivePartners { min_partners } => {
                format!("{{\"MinActivePartners\":{{\"min_partners\":{min_partners}}}}}")
            }
        };
        let s0_mandate_json = format!(
            "{{\"kind\":{kind_json},\"bonus_equity\":{}}}",
            s0_mandate.bonus_equity
        );
        let s0_salt_hex: String = deal.seat_reveals[0]
            .salt
            .0
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let deal_seed_hex: String = deal.deal_seed.iter().map(|b| format!("{b:02x}")).collect();
        let s0_commit_hex = spec.dealt_mandate_commits[0].to_string();
        assert!(!save2_txt.contains("NOTE_S0_SECRET_771"));
        assert!(!save2_txt.contains("731"));
        assert!(!save2_txt.contains("debt_repayment_cred"));
        assert!(!save2_txt.contains(&s0_mandate_dbg));
        assert!(!save2_txt.contains(&s0_mandate_json));
        assert!(!save2_txt.contains(&s0_salt_hex));
        assert!(!save2_txt.contains(&deal_seed_hex));
        assert!(!save2_txt.contains(&s0_commit_hex));
        assert!(!save2_txt.contains("sealed_mandate_deal"));
        assert!(!save2_txt.contains("seat_reveals"));
        assert!(!save2_txt.contains("mandate_commits"));
        assert!(!save2_txt.contains("mandate_reveals"));
        assert!(!save2_txt.contains("vrf_proofs"));
        assert!(!save2_txt.contains("current_turn_salts"));
        assert!(seal2_txt.contains("NOTE_S0_SECRET_771"));
        assert!(seal2_txt.contains("731"));
        assert!(seal2_txt.contains(&s0_mandate_json));
        assert!(seal2_txt.contains(&s0_salt_hex));
        assert!(seal2_txt.contains(&deal_seed_hex));
        assert!(seal2_txt.contains("sealed_mandate_deal"));

        let mut run3 = must_ok(
            TuiHostSession::read_save_and_seal(&save_path, &seal_path, Some(cmap.to_display_map())),
            "resume at Pass B Seat 1 Curtain",
        );
        run3.enable_autosave(save_path.clone(), seal_path.clone());
        assert_eq!(run3.turn(), 1);
        assert_eq!(run3.pass(), PassKind::SubPassB);
        assert!(run3.is_curtain_open());
        assert_eq!(
            must_some(run3.pending_bundle(Seat(0)), "s0 staged bundle").debt_repayment_cred,
            731
        );
        // Active season cannot wipe `.seal`.
        let active_wipe_err = must_err(
            run3.wipe_seal_after_season_export(&seal_path),
            "cannot wipe .seal mid-season",
        );
        assert_eq!(active_wipe_err.code, "SEASON_NOT_FINISHED");

        while run3.phase() == TurnPhase::TalkAndMarket {
            unlock_curtain_and_capture(&mut run3, &mut term, vp, &mut Vec::new());
            if run3.active_human_seat().is_some() {
                must_ok(run3.handle_key_event(ctrl_key('l'), vp), "run3 lock");
            }
        }
        assert_eq!(run3.phase(), TurnPhase::AwaitingMandateReveal);
        let run3_receipt_bytes: Vec<Vec<u8>> = run3
            .public_receipts()
            .iter()
            .map(|r| must_ok(r.to_json_string(), "run3 receipt json").into_bytes())
            .collect();
        assert_eq!(
            run3_receipt_bytes, baseline_receipt_bytes,
            "mid-turn paused/resumed season must produce byte-identical PublicSweepReceipts"
        );
        // C1: `wipe_seal_after_season_export` must still refuse in `AwaitingMandateReveal` and
        // succeed only once `TurnPhase::Completed` is reached.
        let standby_wipe_err = must_err(
            run3.wipe_seal_after_season_export(&seal_path),
            "cannot wipe .seal during AwaitingMandateReveal",
        );
        assert_eq!(standby_wipe_err.code, "SEASON_NOT_FINISHED");
        for _ in 0..run3.seat_count() {
            must_ok(
                run3.apply_post_season_intent(SeatIntent::submit_mandate_reveal()),
                "reveal mandate before C1 wipe",
            );
        }
        assert_eq!(run3.phase(), TurnPhase::Completed);

        must_ok(
            run3.wipe_seal_after_season_export(&seal_path),
            "wipe .seal after season close/export",
        );
        assert!(
            !seal_path.exists(),
            ".seal must be deleted after season export"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_salts_draw_from_sealed_entropy_differ_across_identical_public_tables_stay_out_of_save_json_and_replay_verifies()
     {
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let salts: Vec<RevealSalt> = (0..ring.seat_count.as_u8())
            .map(|i| RevealSalt([0x21_u8.wrapping_add(i); 32]))
            .collect();
        let seed_eval = must_ok(SealedEvalSeed::try_from_bytes([0x55; 32]), "eval seed");
        let (spec, _, deal, eval_seed) = ring_table_to_table_spec_with_explicit_entropy(
            &ring,
            TableId(81_402),
            &[0],
            deal_seed,
            &salts,
            seed_eval,
        )
        .unwrap_or_else(|e| panic!("ring spec: {e}"));

        let mut session_a = must_ok(
            TuiHostSession::from_explicit_setup(
                spec.clone(),
                ring.seed,
                None,
                deal.clone(),
                eval_seed.clone(),
                91,
            ),
            "session A",
        );
        let session_b = must_ok(
            TuiHostSession::from_explicit_setup(spec, ring.seed, None, deal, eval_seed, 91),
            "session B",
        );

        let salt_a = must_ok(
            ClubSessionCheckpoint::turn_reveal_salt(&session_a.host, Seat(0)),
            "salt A",
        );
        let salt_b = must_ok(
            ClubSessionCheckpoint::turn_reveal_salt(&session_b.host, Seat(0)),
            "salt B",
        );
        assert_ne!(salt_a, RevealSalt([0u8; 32]));
        assert_ne!(salt_b, RevealSalt([0u8; 32]));
        assert_ne!(
            salt_a, salt_b,
            "identical public tables must draw independent commit salts from .seal entropy"
        );

        let salt_a_hex: String = salt_a.0.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("ml_salt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save_path = dir.join("salt.save.json");
        let seal_path = dir.join("salt.seal");
        must_ok(
            session_a.write_save_and_seal(&save_path, &seal_path),
            "save salt table",
        );
        let save_txt =
            std::fs::read_to_string(&save_path).unwrap_or_else(|e| panic!("read salt save: {e}"));
        let seal_txt =
            std::fs::read_to_string(&seal_path).unwrap_or_else(|e| panic!("read salt seal: {e}"));
        assert!(
            seal_txt.contains(&salt_a_hex),
            "sealed turn reveal salt hex must be persisted in .seal"
        );
        assert!(
            !save_txt.contains(&salt_a_hex),
            "commit salt hex must never appear in .save.json"
        );

        // Drive session A to season close and verify replay log verifies cleanly.
        let vp = ViewportSize::new(100, 30);
        let mut term = must_ok(Terminal::new(TestBackend::new(100, 30)), "tb");
        while session_a.phase() == TurnPhase::TalkAndMarket {
            unlock_curtain_and_capture(&mut session_a, &mut term, vp, &mut Vec::new());
            if session_a.active_human_seat().is_some() {
                must_ok(session_a.handle_key_event(ctrl_key('l'), vp), "lock");
            }
        }
        let (board, log, _, _) = must_ok(
            session_a.host.finalize_club_season(),
            "finalize club season",
        );
        let replayed = must_ok(league_core::replay_season(&log), "replay_season");
        assert_eq!(replayed.scoreboard, board);
        assert!(!log.turns.is_empty());
        assert_eq!(
            log.turns[0].reveals.get(&0).map(|r| r.salt.clone()),
            Some(salt_a),
            "Turn 1 reveal salt must match .seal-derived salt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_seat_pins_never_echo_build_zero_observations_on_wrong_tries_return_to_curtain_on_third_miss_and_stay_in_seal_only()
     {
        let vp = ViewportSize::new(100, 30);
        let ring = dev_ring_table(1);
        let dir = std::env::temp_dir().join(format!("ml_pins_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save_path = dir.join("club-81501.save.json");
        let seal_path = dir.join("club-81501.seal");

        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_501), &[0, 1], 97),
            "pins session",
        );
        session.enable_autosave(save_path.clone(), seal_path.clone());
        session.enable_seat_pins();

        let mut term = must_ok(Terminal::new(TestBackend::new(100, 30)), "tb");
        assert!(
            session.is_curtain_open(),
            "first seat must open at Curtain to set its PIN before any observation is built"
        );
        session.reset_observe_seat_calls();

        // Arm Seat 0's Curtain and set PIN `"4829"`. Verify digits never echo in the buffer.
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm s0 curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "open s0 pin prompt",
        );
        for d in ['4', '8', '2', '9'] {
            must_ok(session.handle_key_event(key(d), vp), "type s0 pin digit");
            must_ok(
                term.draw(|f| must_ok(session.render_current_frame(f), "draw pin entry")),
                "draw pin entry",
            );
            let buf = screen_text(&term);
            assert!(
                !buf.contains("4829"),
                "PIN digits must never echo in Curtain buffer:\n{buf}"
            );
        }
        assert!(
            screen_text(&term).contains("[****]"),
            "Curtain must show 4 masked stars while digits stay hidden"
        );
        assert_eq!(
            session.observe_seat_call_count(),
            0,
            "setting Curtain PIN must build zero SeatObservations before Enter completes"
        );
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "confirm s0 pin",
        );
        assert!(!session.is_curtain_open());
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        let obs0 = must_ok(session.build_seat_observation(Seat(0)), "s0 obs");
        let s0_mandate = mandate_short_marker(must_some(obs0.own_mandate(), "s0 mandate").kind);
        let s0_mandate_clip: String = s0_mandate.chars().take(20).collect();

        // Lock Seat 0 -> Seat 1 sets its PIN `"7135"`.
        must_ok(
            session.handle_key_event(ctrl_key('l'), vp),
            "lock s0 pass A",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm s1 curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "open s1 pin",
        );
        for d in ['7', '1', '3', '5'] {
            must_ok(session.handle_key_event(key(d), vp), "type s1 pin");
        }
        must_ok(
            term.draw(|f| must_ok(session.render_current_frame(f), "draw s1 pin")),
            "draw s1 pin",
        );
        assert!(!screen_text(&term).contains("7135"));
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "confirm s1 pin",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);

        // Verify parsed `.save.json` contains neither PIN nor PIN field anywhere outside the
        // random 64-hex `eval_vrf_pubkey` values (`review B11`), while `.seal` holds both PINs.
        let save_txt = must_ok(std::fs::read_to_string(&save_path), "read pin save");
        let seal_txt = must_ok(std::fs::read_to_string(&seal_path), "read pin seal");

        enum SaveJson {
            Null,
            Bool,
            Atom(String),
            Array(Vec<SaveJson>),
            Object(Vec<(String, SaveJson)>),
        }
        fn skip_ws(b: &[u8], i: &mut usize) {
            while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\r' | b'\n') {
                *i += 1;
            }
        }
        fn parse_json_str(b: &[u8], i: &mut usize) -> Result<String, &'static str> {
            if b.get(*i) != Some(&b'"') {
                return Err("expected quote");
            }
            *i += 1;
            let mut out: Vec<u8> = Vec::new();
            while *i < b.len() {
                let c = b[*i];
                *i += 1;
                if c == b'"' {
                    return String::from_utf8(out).map_err(|_| "invalid utf-8 in json string");
                }
                if c == b'\\' {
                    let esc = *b.get(*i).ok_or("eof in escape")?;
                    *i += 1;
                    match esc {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let hex_slice = b.get(*i..*i + 4).ok_or("eof in unicode escape")?;
                            let hex_str = std::str::from_utf8(hex_slice)
                                .map_err(|_| "invalid utf-8 in unicode escape")?;
                            let cp = u32::from_str_radix(hex_str, 16)
                                .map_err(|_| "invalid hex in unicode escape")?;
                            *i += 4;
                            let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        other => out.push(other),
                    }
                } else {
                    out.push(c);
                }
            }
            Err("unterminated json string")
        }
        fn parse_json_val(b: &[u8], i: &mut usize) -> Result<SaveJson, &'static str> {
            skip_ws(b, i);
            match *b.get(*i).ok_or("unexpected eof")? {
                b'"' => Ok(SaveJson::Atom(parse_json_str(b, i)?)),
                b'{' => {
                    *i += 1;
                    let mut fields = Vec::new();
                    skip_ws(b, i);
                    if b.get(*i) == Some(&b'}') {
                        *i += 1;
                        return Ok(SaveJson::Object(fields));
                    }
                    loop {
                        skip_ws(b, i);
                        let key = parse_json_str(b, i)?;
                        skip_ws(b, i);
                        if b.get(*i) != Some(&b':') {
                            return Err("expected colon");
                        }
                        *i += 1;
                        let val = parse_json_val(b, i)?;
                        fields.push((key, val));
                        skip_ws(b, i);
                        match b.get(*i) {
                            Some(&b',') => *i += 1,
                            Some(&b'}') => {
                                *i += 1;
                                return Ok(SaveJson::Object(fields));
                            }
                            _ => return Err("expected comma or closing brace"),
                        }
                    }
                }
                b'[' => {
                    *i += 1;
                    let mut items = Vec::new();
                    skip_ws(b, i);
                    if b.get(*i) == Some(&b']') {
                        *i += 1;
                        return Ok(SaveJson::Array(items));
                    }
                    loop {
                        items.push(parse_json_val(b, i)?);
                        skip_ws(b, i);
                        match b.get(*i) {
                            Some(&b',') => *i += 1,
                            Some(&b']') => {
                                *i += 1;
                                return Ok(SaveJson::Array(items));
                            }
                            _ => return Err("expected comma or closing bracket"),
                        }
                    }
                }
                b't' => {
                    if b.get(*i..*i + 4) != Some(b"true") {
                        return Err("expected true");
                    }
                    *i += 4;
                    Ok(SaveJson::Bool)
                }
                b'f' => {
                    if b.get(*i..*i + 5) != Some(b"false") {
                        return Err("expected false");
                    }
                    *i += 5;
                    Ok(SaveJson::Bool)
                }
                b'n' => {
                    if b.get(*i..*i + 4) != Some(b"null") {
                        return Err("expected null");
                    }
                    *i += 4;
                    Ok(SaveJson::Null)
                }
                _ => {
                    let start = *i;
                    while *i < b.len()
                        && !matches!(b[*i], b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t')
                    {
                        *i += 1;
                    }
                    let num_str = std::str::from_utf8(&b[start..*i])
                        .map_err(|_| "invalid utf-8 in json atom")?;
                    Ok(SaveJson::Atom(num_str.to_owned()))
                }
            }
        }
        let mut cursor = 0usize;
        let save_ast = must_ok(
            parse_json_val(save_txt.as_bytes(), &mut cursor),
            "parse save json",
        );
        skip_ws(save_txt.as_bytes(), &mut cursor);
        assert_eq!(cursor, save_txt.len());

        let root_fields = must_some(
            match &save_ast {
                SaveJson::Object(fields) => Some(fields),
                _ => None,
            },
            "save json root must be object",
        );
        let root_vrf = must_some(
            root_fields.iter().find_map(|(k, v)| match (k.as_str(), v) {
                ("eval_vrf_pubkey", SaveJson::Atom(s)) => Some(s.as_str()),
                _ => None,
            }),
            "root eval_vrf_pubkey",
        );
        let spec_vrf = must_some(
            root_fields.iter().find_map(|(k, v)| match (k.as_str(), v) {
                ("spec", SaveJson::Object(spec_fields)) => {
                    spec_fields
                        .iter()
                        .find_map(|(sk, sv)| match (sk.as_str(), sv) {
                            ("eval_vrf_pubkey", SaveJson::Atom(s)) => Some(s.as_str()),
                            _ => None,
                        })
                }
                _ => None,
            }),
            "spec eval_vrf_pubkey",
        );
        assert_eq!(root_vrf.len(), 64);
        assert_eq!(root_vrf, spec_vrf);
        assert!(
            root_vrf
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );

        fn check_save_ast_pin_free(pointer: &str, val: &SaveJson) {
            match val {
                SaveJson::Atom(s) => {
                    if pointer == "/eval_vrf_pubkey" || pointer == "/spec/eval_vrf_pubkey" {
                        return;
                    }
                    assert!(
                        !s.contains("4829") && !s.contains("7135"),
                        "public save leaked PIN at {pointer}: {s}"
                    );
                }
                SaveJson::Array(items) => {
                    for (idx, item) in items.iter().enumerate() {
                        check_save_ast_pin_free(&format!("{pointer}/{idx}"), item);
                    }
                }
                SaveJson::Object(fields) => {
                    for (k, v) in fields {
                        assert!(
                            !k.contains("seat_pins")
                                && !k.contains("session_seat_pins")
                                && !k.contains("4829")
                                && !k.contains("7135"),
                            "public save leaked PIN key `{k}` at {pointer}"
                        );
                        check_save_ast_pin_free(&format!("{pointer}/{k}"), v);
                    }
                }
                SaveJson::Null | SaveJson::Bool => {}
            }
        }
        check_save_ast_pin_free("", &save_ast);
        assert!(!save_txt.contains("session_seat_pins"));
        assert!(seal_txt.contains("4829") && seal_txt.contains("7135"));

        // Seat 1 locks Pass A -> Pass B opens Curtain for Seat 0 (`VerifyPin`).
        must_ok(
            session.handle_key_event(ctrl_key('l'), vp),
            "lock s1 pass A",
        );
        assert!(session.is_curtain_open());
        assert_eq!(session.pass(), PassKind::SubPassB);

        // Reset observation counter: 3 wrong PIN attempts must build ZERO observations and return
        // to the unarmed Curtain after the 3rd miss.
        session.reset_observe_seat_calls();
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm s0 pass B");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "enter verify pin",
        );
        for bad_pin in ["0001", "0002", "0003"] {
            for ch in bad_pin.chars() {
                must_ok(session.handle_key_event(key(ch), vp), "type wrong pin");
            }
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "submit wrong pin",
            );
            must_ok(
                term.draw(|f| must_ok(session.render_current_frame(f), "draw after wrong pin")),
                "draw after wrong pin",
            );
            let buf = screen_text(&term);
            assert!(
                !buf.contains(bad_pin),
                "wrong PIN digits must never appear in buffer:\n{buf}"
            );
            assert!(
                !buf.contains(&s0_mandate_clip) && !buf.contains("Private Mandate"),
                "wrong PIN try must leak zero seat private data:\n{buf}"
            );
            assert_eq!(
                session.observe_seat_call_count(),
                0,
                "wrong PIN `{bad_pin}` must build zero SeatObservations"
            );
            assert!(session.is_curtain_open());
        }
        let reset_buf = screen_text(&term);
        assert!(
            reset_buf.contains("PIN entry failed 3 times"),
            "3rd wrong PIN must reset back to unarmed Curtain notice:\n{reset_buf}"
        );
        // After 3rd miss, Curtain is unarmed (typing `Enter` or digits directly does not unlock).
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "unarmed enter stays on Curtain",
        );
        assert!(session.is_curtain_open());
        assert_eq!(session.observe_seat_call_count(), 0);

        // Saving/resuming at this Curtain retains `.seal` PINs and enforces `VerifyPin` on resume.
        must_ok(
            session.write_save_and_seal(&save_path, &seal_path),
            "save with pin",
        );
        let mut resumed_pin_session = must_ok(
            TuiHostSession::read_save_and_seal(&save_path, &seal_path, None),
            "resume pin session",
        );
        resumed_pin_session.reset_observe_seat_calls();
        resumed_pin_session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(
            resumed_pin_session.handle_key_event(key(' '), vp),
            "re-arm resumed after 3-miss",
        );
        must_ok(
            resumed_pin_session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "re-open verify pin",
        );
        for ch in "4829".chars() {
            must_ok(
                resumed_pin_session.handle_key_event(key(ch), vp),
                "type correct pin",
            );
        }
        must_ok(
            resumed_pin_session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "submit correct pin",
        );
        assert!(!resumed_pin_session.is_curtain_open());
        resumed_pin_session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(
            term.draw(|f| {
                must_ok(
                    resumed_pin_session.render_current_frame(f),
                    "draw unlocked s0",
                )
            }),
            "draw unlocked s0",
        );
        assert!(
            resumed_pin_session.observe_seat_call_count() >= 1,
            "correct PIN unlock must build active SeatObservation"
        );
        let unlocked_buf = screen_text(&term);
        assert!(
            unlocked_buf.contains("Seat 0 Private Vault")
                && unlocked_buf.contains(&s0_mandate_clip),
            "unlocked Seat 0 must display own private vault:\n{unlocked_buf}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_formatting_redacts_seat_pins_pin_entry_digits_and_notes() {
        let vp = ViewportSize::new(100, 30);
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_509), &[0, 1], 97),
            "debug redaction session",
        );
        session.enable_seat_pins();
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "enter initial pin prompt",
        );
        for d in ['4', '8', '2'] {
            must_ok(
                session.handle_key_event(key(d), vp),
                "type partial pin digit",
            );
        }
        let partial_dbg = format!("{session:?}");
        let partial_pretty = format!("{session:#?}");
        assert!(
            !partial_dbg.contains("482") && !partial_pretty.contains("482"),
            "partial CurtainPinEntry digits must be redacted from Debug:\n{partial_dbg}"
        );
        assert!(
            partial_dbg.contains("<redacted>") && partial_pretty.contains("<redacted>"),
            "Debug output must visibly mark redacted secrets:\n{partial_dbg}"
        );

        must_ok(
            session.handle_key_event(key('9'), vp),
            "type final pin digit",
        );
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "confirm pin",
        );
        assert!(!session.is_curtain_open());
        assert_eq!(session.seat_pins[0].as_deref(), Some("4829"));

        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key('n'), vp), "open notes");
        for ch in "SECRET_NOTE_DEBUG_902".chars() {
            must_ok(session.handle_key_event(key(ch), vp), "type note char");
        }
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "save note",
        );
        assert_eq!(session.seat_notes[0], "SECRET_NOTE_DEBUG_902");

        let post_dbg = format!("{session:?}");
        let post_pretty = format!("{session:#?}");
        for text in [&post_dbg, &post_pretty] {
            assert!(
                !text.contains("4829"),
                "seat_pins must be redacted from Debug:\n{text}"
            );
            assert!(
                !text.contains("SECRET_NOTE_DEBUG_902"),
                "seat_notes must be redacted from Debug:\n{text}"
            );
            assert!(text.contains("<redacted>"));
        }

        // Verify staged bundle & CurtainPinEntry Debug formatting also redact planted secrets.
        must_ok(
            session.apply_seat_intent(
                Seat(0),
                league_seat_types::SeatIntent::update_bundle(
                    league_seat_types::BundleDraftAction::SetDebtRepaymentCred(765_432),
                ),
            ),
            "stage debt repayment marker",
        );
        session.seat_states[0].apply_note_key(key('Z'));
        let pin_entry_only = CurtainPinEntry {
            mode: CurtainPinMode::VerifyPin,
            digits: "7391".to_owned(),
            wrong_tries: 1,
        };
        let curtain_only = CurtainState {
            next_seat: Seat(0),
            space_armed: true,
            pin_entry: Some(pin_entry_only.clone()),
            locked_out_reset: false,
        };
        let all_dbg = [
            format!("{pin_entry_only:?}"),
            format!("{pin_entry_only:#?}"),
            format!("{curtain_only:?}"),
            format!("{curtain_only:#?}"),
            format!("{session:?}"),
            format!("{session:#?}"),
        ];
        for text in &all_dbg {
            assert!(text.contains("<redacted>"), "missing <redacted>:\n{text}");
            for secret in ["4829", "7391", "SECRET_NOTE_DEBUG_902", "765432"] {
                assert!(
                    !text.contains(secret),
                    "planted secret `{secret}` leaked in Debug:\n{text}"
                );
            }
        }

        // Also build a real `SeatScreenView` for unlocked Seat 0 (carrying Seat 0's mandate,
        // Vault note, and staged debt repayment) and verify `{:?}`/`{:#?}` of `&view`, `&view.zones`,
        // each inner `ViewPanel`, `&view.status_line`, and `&view.modal` contain zero secret text.
        must_ok(
            session.handle_key_event(key('2'), vp),
            "switch composer to bundle tab so staged debt_repay renders",
        );
        must_ok(
            session.handle_key_event(key('r'), vp),
            "open chronicle modal",
        );
        let real_view = must_ok(
            session.build_current_view(vp),
            "build real seat view with planted note/mandate/bundle",
        );
        let obs0 = must_ok(session.build_seat_observation(Seat(0)), "obs0 debug view");
        let mandate0_marker =
            mandate_short_marker(must_some(obs0.own_mandate(), "s0 mandate").kind);
        let plain = real_view.plain_text();
        assert!(
            plain.contains(&mandate0_marker),
            "view plain_text must hold mandate:\n{plain}"
        );
        assert!(
            plain.contains("SECRET_NOTE_DEBUG_902"),
            "view plain_text must hold note:\n{plain}"
        );
        assert!(
            plain.contains("765432"),
            "view plain_text must hold staged debt repayment:\n{plain}"
        );
        let mut inner_view_dbg = vec![
            format!("{real_view:?}"),
            format!("{real_view:#?}"),
            format!("{:?}", real_view.zones),
            format!("{:#?}", real_view.zones),
            format!("{:?}", real_view.status_line),
            format!("{:#?}", real_view.status_line),
            format!("{:?}", real_view.modal),
            format!("{:#?}", real_view.modal),
        ];
        for zp in &real_view.zones {
            inner_view_dbg.push(format!("{:?}", zp.panel));
            inner_view_dbg.push(format!("{:#?}", zp.panel));
        }
        for text in &inner_view_dbg {
            assert!(text.contains("<redacted>"), "missing <redacted>:\n{text}");
            for secret in [&mandate0_marker, "SECRET_NOTE_DEBUG_902", "765432"] {
                assert!(
                    !text.contains(secret),
                    "real view building block leaked `{secret}` in Debug:\n{text}"
                );
            }
        }
    }

    #[test]
    fn read_save_and_seal_refuses_every_bad_checkpoint_rule_by_name_and_builds_no_session() {
        let dir =
            std::env::temp_dir().join(format!("ml_tui_bad_seal_rules_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir bad_seal");
        let save_path = dir.join("club-81520.save.json");
        let seal_path = dir.join("club-81520.seal");

        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_520), &[0, 1], 31),
            "setup bad_seal session",
        );
        must_ok(
            session.write_save_and_seal(&save_path, &seal_path),
            "write valid save/seal",
        );
        let base_save = must_ok(std::fs::read_to_string(&save_path), "read valid save");
        let base_seal = must_ok(std::fs::read_to_string(&seal_path), "read valid seal");

        let cases: &[(&str, &str, &str)] = &[
            (
                "INVALID_CHECKPOINT_COMMITTED_LEN",
                "\"session_sub_pass_b_committed\":[false,false,false,false]",
                "\"session_sub_pass_b_committed\":[false,false]",
            ),
            (
                "INVALID_CHECKPOINT_NOTES_LEN",
                "\"session_seat_notes\":[\"\",\"\",\"\",\"\"]",
                "\"session_seat_notes\":[\"\",\"\"]",
            ),
            (
                "INVALID_CHECKPOINT_PINS_LEN",
                "\"session_seat_pins\":[null,null,null,null]",
                "\"session_seat_pins\":[null,null]",
            ),
            (
                "INVALID_CHECKPOINT_PINS_LEN",
                "\"session_seat_pins\":[null,null,null,null],\"session_pins_enabled\":false",
                "\"session_seat_pins\":[],\"session_pins_enabled\":true",
            ),
            (
                "INVALID_CHECKPOINT_PIN_FORMAT",
                "\"session_seat_pins\":[null,null,null,null]",
                "\"session_seat_pins\":[\"12a4\",null,null,null]",
            ),
            (
                "CONFLICTING_CHECKPOINT_CLOCK",
                "\"session_turn_clock_secs\":null,\"session_untimed\":false",
                "\"session_turn_clock_secs\":210,\"session_untimed\":true",
            ),
            (
                "INVALID_CHECKPOINT_TURN_CLOCK",
                "\"session_turn_clock_secs\":null,\"session_untimed\":false",
                "\"session_turn_clock_secs\":179,\"session_untimed\":false",
            ),
            (
                "INVALID_CHECKPOINT_TURN_CLOCK",
                "\"session_turn_clock_secs\":null,\"session_untimed\":false",
                "\"session_turn_clock_secs\":301,\"session_untimed\":false",
            ),
            (
                "INVALID_CHECKPOINT_PASS_OFFSET",
                "\"pass_offset\":0,",
                "\"pass_offset\":9,",
            ),
            (
                "INVALID_SEAT",
                "\"curtain_next_seat\":null",
                "\"curtain_next_seat\":9",
            ),
            (
                "SEAL_LAYOUT_SEED_MISMATCH",
                "\"layout_seed\":1,",
                "\"layout_seed\":2,",
            ),
        ];

        for (idx, &(expected_code, from, to)) in cases.iter().enumerate() {
            assert!(
                base_seal.contains(from),
                "case {idx} ({expected_code}) pattern `{from}` not found in base seal"
            );
            let bad_seal = base_seal.replacen(from, to, 1);
            let bad_seal_path = dir.join(format!("bad-{idx}.seal"));
            must_ok(std::fs::write(&bad_seal_path, bad_seal), "write bad seal");
            let err = match TuiHostSession::read_save_and_seal(&save_path, &bad_seal_path, None) {
                Ok(_) => panic!("case {idx} ({expected_code}) unexpectedly constructed session"),
                Err(err) => err,
            };
            let combined = format!("{} | {}", err.code, err.message);
            assert!(
                combined.contains(expected_code),
                "case {idx}: expected `{expected_code}` in `{combined}`"
            );
        }

        // Also shrink `session_pending_bundles` array from 4 to 2 elements without serde_json.
        let needle = "\"session_pending_bundles\":[";
        let start = base_seal
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle}"))
            + needle.len();
        let after = &base_seal[start..];
        let end_rel = after
            .find("],\"session_sub_pass_b_committed\"")
            .unwrap_or_else(|| panic!("missing bundle list end"));
        let mut depth = 0_i32;
        let mut first_end = None;
        for (offset, b) in after[..end_rel].bytes().enumerate() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        first_end = Some(offset + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let first_elem = &after[..first_end.unwrap_or_else(|| panic!("first bundle"))];
        let bad_bundles_seal = format!(
            "{}{first_elem},{first_elem}{}",
            &base_seal[..start],
            &after[end_rel..]
        );
        let bad_bundles_path = dir.join("bad-bundles.seal");
        must_ok(
            std::fs::write(&bad_bundles_path, bad_bundles_seal),
            "write bad bundles seal",
        );
        let bundles_err =
            match TuiHostSession::read_save_and_seal(&save_path, &bad_bundles_path, None) {
                Ok(_) => panic!("short session_pending_bundles unexpectedly constructed session"),
                Err(err) => err,
            };
        assert!(
            bundles_err
                .message
                .contains("INVALID_CHECKPOINT_BUNDLES_LEN"),
            "expected INVALID_CHECKPOINT_BUNDLES_LEN, got: {}",
            bundles_err.message
        );

        // Also test tampered `.save.json` mismatch -> SAVE_SEAL_SNAPSHOT_MISMATCH.
        let bad_save = base_save.replacen("\"turn\": 1,", "\"turn\": 9,", 1);
        assert_ne!(bad_save, base_save);
        let bad_save_path = dir.join("bad-save.json");
        must_ok(std::fs::write(&bad_save_path, bad_save), "write bad save");
        let err = match TuiHostSession::read_save_and_seal(&bad_save_path, &seal_path, None) {
            Ok(_) => panic!("tampered save unexpectedly constructed session"),
            Err(err) => err,
        };
        assert!(
            err.message.contains("SAVE_SEAL_SNAPSHOT_MISMATCH"),
            "expected SAVE_SEAL_SNAPSHOT_MISMATCH, got: {}",
            err.message
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lobby_refuses_every_invalid_seed_seat_and_clock_input_by_name_and_holds_no_private_state() {
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let mut lobby = LobbyHostSession::new(LobbyCliOverrides::default());

        // Before start: Debug & view contain zero mandates, salts, VRF state, or Private Vault.
        let dbg = format!("{lobby:?} | {lobby:#?}");
        must_ok(
            terminal.draw(|f| lobby.render_frame(f)),
            "draw initial lobby",
        );
        let view_txt = screen_text(&terminal);
        for surface in [&dbg, &view_txt] {
            for secret in [
                "PrivateMandate",
                "Private Vault",
                "SealedMandateDeal",
                "eval_vrf",
                "commit_salt_entropy",
            ] {
                assert!(
                    !surface.contains(secret),
                    "Lobby leaked `{secret}` before start:\n{surface}"
                );
            }
        }
        assert!(view_txt.contains("Club Mode Lobby") && view_txt.contains("Seat Count: 4"));

        // 1. ZERO HUMANS via Space on Seat 0 row -> NO_HUMAN_SEATS + scrubbed REFUSED banner.
        lobby.handle_key_event(key_code(SeatKeyCode::Down), vp);
        lobby.handle_key_event(key(' '), vp);
        assert!(lobby.state().human_seat_indices().is_empty());
        let err_no_human = must_err(
            lobby.validate_and_start(TableId(81_601), 1, None),
            "0 humans must fail",
        );
        assert_eq!(err_no_human.code, "NO_HUMAN_SEATS");
        assert_eq!(lobby.last_error().map(|e| e.code), Some("NO_HUMAN_SEATS"));
        must_ok(
            terminal.draw(|f| lobby.render_frame(f)),
            "draw lobby error banner",
        );
        let err_screen = screen_text(&terminal);
        assert!(err_screen.contains("REFUSED [NO_HUMAN_SEATS]:"));

        // Restore Seat 0 = Human.
        lobby.handle_key_event(key(' '), vp);
        assert_eq!(lobby.state().human_seat_indices(), vec![0]);

        // 2. INVALID_SEAT_COUNT (`3` and `7`, defensive host bounds outside UI range).
        for bad_n in [3_u8, 7] {
            let err = must_err(
                lobby.validate_params_and_start(
                    bad_n,
                    &[0],
                    "1",
                    false,
                    210,
                    false,
                    TableId(81_601),
                    1,
                    None,
                ),
                "bad seat count",
            );
            assert_eq!(err.code, "INVALID_SEAT_COUNT");
        }

        // Navigate Lobby down to the Seed row (`focus_row == 5` when seat_count == 4).
        for _ in 0..4 {
            lobby.handle_key_event(key_code(SeatKeyCode::Down), vp);
        }
        assert_eq!(lobby.state().focus_row(), 5);

        let clear_and_type_seed = |l: &mut LobbyHostSession, text: &str| {
            for _ in 0..24 {
                l.handle_key_event(key_code(SeatKeyCode::Backspace), vp);
            }
            for ch in text.chars() {
                l.handle_key_event(key(ch), vp);
            }
        };

        // 3. INVALID_SEED_SYNTAX (`""` via UI Backspace and `"abc"`).
        lobby.handle_key_event(key_code(SeatKeyCode::Backspace), vp);
        assert_eq!(lobby.state().seed_text(), "");
        assert_eq!(
            must_err(
                lobby.validate_and_start(TableId(81_601), 1, None),
                "empty seed"
            )
            .code,
            "INVALID_SEED_SYNTAX"
        );
        assert_eq!(
            must_err(
                lobby.validate_params_and_start(
                    4,
                    &[0],
                    "abc",
                    false,
                    210,
                    false,
                    TableId(81_601),
                    1,
                    None,
                ),
                "alpha seed"
            )
            .code,
            "INVALID_SEED_SYNTAX"
        );

        // 4. RESERVED_SEED_FORBIDDEN (probe/held-out/sealed endpoints typed into Lobby UI).
        for reserved in [
            "1000000",
            "1099999",
            "2000000",
            "2099999",
            &format!("{}", 1_u64 << 63),
        ] {
            clear_and_type_seed(&mut lobby, reserved);
            assert_eq!(lobby.state().seed_text(), reserved);
            let err = must_err(
                lobby.validate_and_start(TableId(81_601), 1, None),
                "reserved seed",
            );
            assert_eq!(
                err.code, "RESERVED_SEED_FORBIDDEN",
                "seed `{reserved}` got `{}`",
                err.code
            );
        }

        // 5. SEED_POOL_MISMATCH (Train / Probe non-reserved / HeldOut non-reserved typed into UI).
        for non_dev in ["10000", "1000050", "2000050"] {
            clear_and_type_seed(&mut lobby, non_dev);
            assert_eq!(lobby.state().seed_text(), non_dev);
            let err = must_err(
                lobby.validate_and_start(TableId(81_601), 1, None),
                "non-dev seed",
            );
            assert_eq!(
                err.code, "SEED_POOL_MISMATCH",
                "seed `{non_dev}` got `{}`",
                err.code
            );
        }

        // 6. INVALID_TURN_CLOCK (`179` and `301`, defensive host bounds outside UI step 180..=300).
        clear_and_type_seed(&mut lobby, "1");
        assert_eq!(lobby.state().seed_text(), "1");
        for bad_clock in [179_u16, 301] {
            let err = must_err(
                lobby.validate_params_and_start(
                    4,
                    &[0],
                    "1",
                    false,
                    bad_clock,
                    false,
                    TableId(81_601),
                    1,
                    None,
                ),
                "bad clock",
            );
            assert_eq!(err.code, "INVALID_TURN_CLOCK");
        }

        // 7. Valid 5-seat Lobby start (`Humans = [0, 2]`, dev seed `1`): starts behind Seat 0
        // Curtain via `open_curtain_for_seat`, draws 0 SeatObservations beforehand, and sets
        // DEFAULT_CLUB_HUMAN_REGENT_DOCTRINE on all human seats.
        lobby.state_mut().set_seat_count_step(true);
        lobby.state_mut().toggle_seat_role(Seat(2));
        let session = must_ok(
            lobby.validate_and_start(TableId(81_602), 13, None),
            "valid 5-seat lobby start",
        );
        assert!(session.is_curtain_open(), "Lobby start must open Curtain");
        assert_eq!(session.seat_count(), 5);
        let spec = session.host.public_spec();
        assert_eq!(spec.seats[0].identity, SeatIdentity::Human);
        assert_eq!(
            spec.seats[0].regent,
            Some(league_core::DEFAULT_CLUB_HUMAN_REGENT_DOCTRINE)
        );
        assert_eq!(spec.seats[1].identity, SeatIdentity::AiSyndicate);
        assert_eq!(spec.seats[1].regent, None);
        assert_eq!(spec.seats[2].identity, SeatIdentity::Human);
        assert_eq!(
            spec.seats[2].regent,
            Some(league_core::DEFAULT_CLUB_HUMAN_REGENT_DOCTRINE)
        );
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw lobby curtain")),
            "draw lobby curtain",
        );
        assert_eq!(session.observe_seat_call_count(), 0);
        let ctxt = screen_text(&terminal);
        assert!(ctxt.contains("Hand keyboard to Seat 0"));
        assert!(!ctxt.contains("Private Vault"));
    }

    #[test]
    fn lobby_built_table_equals_equivalent_cli_flag_table_and_cli_overrides_win() {
        let vp = ViewportSize::new(100, 30);
        let mut lobby = LobbyHostSession::new(LobbyCliOverrides::default());
        // Navigate down to clock row (`focus_row == 6`) and bump `210 -> 240`, then Pins (`7`).
        for _ in 0..6 {
            lobby.handle_key_event(key_code(SeatKeyCode::Down), vp);
        }
        lobby.handle_key_event(key_code(SeatKeyCode::Right), vp);
        lobby.handle_key_event(key_code(SeatKeyCode::Right), vp);
        assert_eq!(lobby.state().turn_clock_secs(), 240);
        lobby.handle_key_event(key_code(SeatKeyCode::Down), vp);
        lobby.handle_key_event(key(' '), vp);
        assert!(lobby.state().pins_enabled());

        let from_lobby = must_ok(
            lobby.validate_and_start(TableId(81_610), 19, None),
            "lobby default table",
        );

        let ring = dev_ring_table(1);
        let mut from_flags = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_610), &[0], 19),
            "equivalent cli table",
        );
        from_flags.configure_turn_clock(Some(240));
        from_flags.enable_seat_pins();

        let mut spec_a = from_lobby.host.public_spec();
        let mut spec_b = from_flags.host.public_spec();
        // `eval_vrf_pubkey` is fresh OS CSPRNG per table start; compare all table parameters cleanly.
        spec_a.eval_vrf_pubkey = None;
        spec_b.eval_vrf_pubkey = None;
        assert_eq!(spec_a, spec_b);
        assert_eq!(from_lobby.pass_budget_secs(), from_flags.pass_budget_secs());
        assert_eq!(from_lobby.pins_enabled, from_flags.pins_enabled);
        assert_eq!(from_lobby.turn(), from_flags.turn());
        assert_eq!(from_lobby.phase(), from_flags.phase());

        // CLI overrides (`--turn-clock 180 --pins`) beat conflicting Lobby choices (`untimed`, `pins: false`).
        let mut cli_wins = LobbyHostSession::new(LobbyCliOverrides {
            turn_clock_secs: Some(180),
            untimed: false,
            pins_enabled: true,
            ..LobbyCliOverrides::default()
        });
        cli_wins.state_mut().set_untimed(true);
        cli_wins.state_mut().set_pins_enabled(false);
        let sess_override = must_ok(
            cli_wins.validate_and_start(TableId(81_611), 19, None),
            "cli overrides win timed+pins",
        );
        assert_eq!(sess_override.pass_budget_secs(), Some(135));
        assert!(sess_override.pins_enabled);

        // CLI `--untimed` beats Lobby `turn_clock_secs: 300`.
        let mut cli_untimed = LobbyHostSession::new(LobbyCliOverrides {
            turn_clock_secs: None,
            untimed: true,
            pins_enabled: false,
            ..LobbyCliOverrides::default()
        });
        for _ in 0..6 {
            cli_untimed.handle_key_event(key_code(SeatKeyCode::Down), vp);
        }
        for _ in 0..6 {
            cli_untimed.handle_key_event(key_code(SeatKeyCode::Right), vp);
        }
        let sess_untimed = must_ok(
            cli_untimed.validate_and_start(TableId(81_612), 19, None),
            "cli untimed wins",
        );
        assert_eq!(sess_untimed.pass_budget_secs(), None);
    }

    #[test]
    fn awaiting_mandate_reveal_frames_before_last_reveal_show_public_standby_and_zero_mandates() {
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut session, headless, _) =
            build_explicit_sessions(&ring, TableId(81_620), &[0], deal_seed, [0x77; 32], 61);
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let n = usize::from(session.seat_count());

        let mut all_markers = Vec::new();
        for s in 0..n as u8 {
            let m = *must_some(
                must_ok(headless.observe_seat(Seat(s)), "obs").own_mandate(),
                "mandate",
            );
            all_markers.push(mandate_short_marker(m.kind));
        }

        while session.phase() == TurnPhase::TalkAndMarket {
            if session.is_curtain_open() {
                session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(session.handle_key_event(key(' '), vp), "curtain space");
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "curtain enter",
                );
                session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            }
            must_ok(session.handle_key_event(ctrl_key('l'), vp), "advance turn");
        }
        assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);

        // Between the last Sweep (0/N) and the N-th reveal (N-1/N), every frame shows standby and
        // zero mandates for any seat (even seats whose individual reveal was already submitted).
        for count in 0..n {
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw standby")),
                "draw standby",
            );
            let buf = screen_text(&terminal);
            assert!(buf.contains("Session Standby"));
            assert!(buf.contains("AwaitingMandateReveal"));
            assert!(buf.contains(&format!("{count}/{n}")));
            assert!(!buf.contains("End of Season"));
            assert!(!buf.contains("Private Vault"));
            for marker in &all_markers {
                assert!(
                    !buf.contains(marker),
                    "frame at {count}/{n} reveals leaked mandate `{marker}`:\n{buf}"
                );
            }
            if count + 1 < n {
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "submit reveal",
                );
                assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
            }
        }

        // N-th reveal finalizes the season -> Completed 4-tab screen displays every mandate on Tab 2.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "submit final N-th reveal",
        );
        assert_eq!(session.phase(), TurnPhase::Completed);
        must_ok(session.handle_key_event(key('2'), vp), "tab 2 mandates");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw tab 2")),
            "draw tab 2",
        );
        let tab2 = screen_text(&terminal);
        assert!(tab2.contains("End of Season"));
        for marker in &all_markers {
            assert!(
                tab2.contains(marker),
                "post-finalize Tab 2 missing mandate `{marker}`:\n{tab2}"
            );
        }
    }

    #[test]
    fn replay_export_writes_verified_log_and_wipes_seal_while_failed_export_keeps_seal_and_shows_reason()
     {
        let dir =
            std::env::temp_dir().join(format!("ml_replay_export_gate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir export test");
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let ring = dev_ring_table(1);

        let drive_to_completed = |tid: TableId, save_dir: &Path| {
            let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
            let (mut session, _headless, _) =
                build_explicit_sessions(&ring, tid, &[0], deal_seed, [0x77; 32], 67);
            let sp = save_dir.join(format!("club-{}.save.json", tid.0));
            let sl = save_dir.join(format!("club-{}.seal", tid.0));
            let rp = save_dir.join(format!("club-{}.replay.json", tid.0));
            session.enable_autosave(sp, sl.clone());
            while session.phase() == TurnPhase::TalkAndMarket {
                if session.is_curtain_open() {
                    session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                    must_ok(session.handle_key_event(key(' '), vp), "space");
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                        "enter",
                    );
                    session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                }
                must_ok(session.handle_key_event(ctrl_key('l'), vp), "advance");
            }
            for _ in 0..session.seat_count() {
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "reveal",
                );
            }
            assert_eq!(session.phase(), TurnPhase::Completed);
            (session, sl, rp)
        };

        // Case A: successful real export writes verified replay JSON and wipes `.seal`.
        let dir_ok = dir.join("ok");
        must_ok(std::fs::create_dir_all(&dir_ok), "mkdir ok");
        let (mut sess_ok, seal_ok, replay_ok) = drive_to_completed(TableId(81_631), &dir_ok);
        assert!(seal_ok.exists(), ".seal must exist before export");
        must_ok(sess_ok.handle_key_event(key('4'), vp), "tab 4 ok");
        must_ok(sess_ok.handle_key_event(key('e'), vp), "export replay ok");
        assert!(!seal_ok.exists(), "successful export must wipe .seal");
        assert!(replay_ok.exists(), "successful export must write replay");
        assert!(!sess_ok.has_partial_post_season_failure());
        let parsed = must_ok(
            SeasonReplayLog::from_club_json_slice(&must_ok(std::fs::read(&replay_ok), "read")),
            "verify exported replay json",
        );
        assert!(parsed.turns.len() >= 24);
        // Step 7b opt-in scrubbed transcript export from Tab 4 (`t`) after completion.
        let tx_ok = dir_ok.join("club-81631.transcript.json");
        assert!(!tx_ok.exists(), "transcript must stay absent before opt-in");
        sess_ok.seat_notes[0] = "Contact trader.synthetic@example.test".to_owned();
        must_ok(sess_ok.handle_key_event(key('4'), vp), "tab 4 tx");
        must_ok(
            sess_ok.handle_key_event(key('t'), vp),
            "export transcript ok",
        );
        assert!(tx_ok.exists(), "t on completed screen writes transcript");
        let loaded_tx = must_ok(
            league_relay::load_scrubbed_transcript_file(&tx_ok),
            "parse exported club transcript",
        );
        assert!(loaded_tx.opt_in_confirmed);
        assert!(
            loaded_tx
                .entries
                .iter()
                .all(|e| !e.body_scrubbed.contains("trader.synthetic@example.test"))
        );
        must_ok(
            terminal.draw(|f| must_ok(sess_ok.render_current_frame(f), "draw tab 4 ok")),
            "draw tab 4 ok",
        );
        let ok_screen = screen_text(&terminal);
        assert!(ok_screen.contains("Exported & Verified"));

        // ExportTranscript refused before Completed phase & handles IO failure cleanly.
        let mut early_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(81_633), 4, 1, 7),
            "early sess",
        );
        assert!(
            early_sess
                .apply_seat_intent(Seat(0), SeatIntent::export_transcript())
                .is_err()
        );

        // Case B: failed real export (target replay path is an existing non-empty directory) preserves
        // `.seal` on disk, flags partial failure (exit 3), and displays why on screen.
        let dir_fail = dir.join("fail");
        must_ok(std::fs::create_dir_all(&dir_fail), "mkdir fail");
        let (mut sess_fail, seal_fail, replay_fail) =
            drive_to_completed(TableId(81_632), &dir_fail);
        must_ok(
            std::fs::create_dir_all(replay_fail.join("blocking_subdir")),
            "make replay target an unreplaceable directory",
        );
        must_ok(
            std::fs::create_dir_all(dir_fail.join("club-81632.transcript.json/block_tx")),
            "make transcript target an unreplaceable directory",
        );
        assert!(
            sess_fail
                .apply_seat_intent(Seat(0), SeatIntent::export_transcript())
                .is_err()
        );
        assert!(seal_fail.exists());
        must_ok(sess_fail.handle_key_event(key('4'), vp), "tab 4 fail");
        let export_err = must_err(
            sess_fail.handle_key_event(key('e'), vp),
            "failing export must return error",
        );
        assert_eq!(export_err.code, "TUI_REPLAY_EXPORT_FAILED");
        assert!(seal_fail.exists(), "failed export must keep .seal intact");
        assert!(sess_fail.has_partial_post_season_failure());
        must_ok(
            terminal.draw(|f| must_ok(sess_fail.render_current_frame(f), "draw tab 4 fail")),
            "draw tab 4 fail",
        );
        let fail_screen = screen_text(&terminal);
        assert!(fail_screen.contains("Export Failed"));
        assert!(fail_screen.contains("TUI_REPLAY_EXPORT_FAILED"));
        assert!(fail_screen.contains("Replay export failed"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn six_seat_mixed_humans_and_bots_end_of_season_hides_mandates_until_final_reveal() {
        let dir = std::env::temp_dir().join(format!("ml_six_seat_eos_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir 6-seat eos");
        let save_path = dir.join("club-81640.save.json");
        let seal_path = dir.join("club-81640.seal");
        let replay_path = dir.join("club-81640.replay.json");

        let ring = dev_ring_table_for_seats(1, SeatCount::Six);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0, 2, 4]);
        let (mut session, mut headless, _cmap) = build_explicit_sessions(
            &ring,
            TableId(81_640),
            &[0, 2, 4],
            deal_seed,
            [0x79; 32],
            71,
        );
        assert_eq!(session.seat_count(), 6);
        session.enable_autosave(save_path, seal_path.clone());

        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "100x30");
        let mut frames = Vec::new();

        // Play all 24..=32 turns through AwaitingMandateReveal on 6 seats (Humans=[0, 2, 4], Bots=[1, 3, 5]).
        while session.phase() == TurnPhase::TalkAndMarket {
            let t = session.turn();
            let mut headless_bundles = vec![SealedOrderBundle::default(); 6];
            for offset in 0..6 {
                let s = u8::try_from((usize::from(t - 1) + offset) % 6).unwrap_or(0);
                if matches!(s, 0 | 2 | 4) {
                    unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut frames);
                    assert_eq!(session.active_human_seat(), Some(Seat(s)));
                    draw_and_capture(&session, &mut terminal, vp, t, Some(s), &mut frames);
                    must_ok(session.handle_key_event(ctrl_key('l'), vp), "6-seat lock A");
                } else {
                    let obs = must_ok(headless.observe_seat(Seat(s)), "6-seat bot obs A");
                    let m = *must_some(obs.own_mandate(), "6-seat bot m A");
                    for act in ClubBot::new(headless.bot_tie_seed()).plan_pass_a(&obs, &m) {
                        must_ok(headless.apply_market_action(act), "6-seat bot act A");
                    }
                }
            }
            must_ok(headless.begin_cancel_lock(), "6-seat headless cancel lock");
            for offset in 0..6 {
                let s = u8::try_from((usize::from(t - 1) + offset) % 6).unwrap_or(0);
                if matches!(s, 0 | 2 | 4) {
                    unlock_curtain_and_capture(&mut session, &mut terminal, vp, &mut frames);
                    assert_eq!(session.active_human_seat(), Some(Seat(s)));
                    draw_and_capture(&session, &mut terminal, vp, t, Some(s), &mut frames);
                    must_ok(session.handle_key_event(ctrl_key('l'), vp), "6-seat lock B");
                } else {
                    let obs = must_ok(headless.observe_seat(Seat(s)), "6-seat bot obs B");
                    let m = *must_some(obs.own_mandate(), "6-seat bot m B");
                    let (acts, bundle) =
                        ClubBot::new(headless.bot_tie_seed()).plan_pass_b_and_bundle(&obs, &m);
                    for act in acts {
                        must_ok(headless.apply_market_action(act), "6-seat bot act B");
                    }
                    headless_bundles[usize::from(s)] = bundle;
                }
            }
            let mut reveals = BTreeMap::new();
            for s in 0..6_u8 {
                reveals.insert(
                    s,
                    OrderReveal {
                        bundle: std::mem::take(&mut headless_bundles[usize::from(s)]),
                        salt: must_ok(
                            ClubSessionCheckpoint::turn_reveal_salt(&headless, Seat(s)),
                            "6-seat headless salt",
                        ),
                    },
                );
            }
            must_ok(headless.commit_and_reveal_all(&reveals), "6-seat commit");
            must_ok(headless.sweep_turn(), "6-seat sweep");
        }

        assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
        let (_sb, log, _sec, _met) =
            must_ok(headless.finalize_club_season(), "6-seat finalize headless");
        let (replay_out, _) = must_ok(replay_season_with_state_predicates(&log), "6-seat replay");
        let mandates: Vec<MandateLeakSpec> = log
            .mandate_reveals
            .iter()
            .map(|r| build_mandate_leak_spec(&must_some(r.as_ref(), "rev").mandate))
            .collect();
        let salt_hexes: Vec<String> = log
            .mandate_reveals
            .iter()
            .map(|r| {
                must_some(r.as_ref(), "rev")
                    .salt
                    .0
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            })
            .collect();
        let mut drawn_shocks = Vec::new();
        for lt in &log.turns {
            for shock in &lt.drawn_shocks {
                drawn_shocks.push((shock.realize_turn, shock.forecast_turn, shock.magnitude_bps));
            }
        }

        // Every AwaitingMandateReveal frame from 0/6 through 5/6 shows strictly public standby
        // and ZERO mandates of any of the 6 seats.
        for count in 0..6_usize {
            draw_and_capture(
                &session,
                &mut terminal,
                vp,
                headless.turn(),
                None,
                &mut frames,
            );
            let txt = screen_text(&terminal);
            assert!(txt.contains("Session Standby"));
            assert!(txt.contains(&format!("{count}/6")));
            assert!(!txt.contains("End of Season"));
            for m in &mandates {
                assert!(
                    !txt.contains(&m.short_full) && !txt.contains(&m.bonus_line),
                    "6-seat reveal frame {count}/6 leaked mandate `{}`:\n{txt}",
                    m.short_full
                );
            }
            if count + 1 < 6 {
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "6-seat submit reveal",
                );
                assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
            }
        }
        assert_no_season_leaks(
            &frames,
            &mandates,
            &salt_hexes,
            &replay_out.state_digests,
            &drawn_shocks,
        );

        // 6th reveal transitions to Completed 4-tab End-of-Season showing all 6 seats & mandates.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "6-seat final reveal",
        );
        assert_eq!(session.phase(), TurnPhase::Completed);
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "6-seat draw tab 1")),
            "6-seat draw tab 1",
        );
        let tab1 = screen_text(&terminal);
        for s in 0..6 {
            assert!(
                tab1.contains(&format!("S{s} ")),
                "Tab 1 missing S{s}:\n{tab1}"
            );
        }
        must_ok(session.handle_key_event(key('2'), vp), "6-seat tab 2");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "6-seat draw tab 2")),
            "6-seat draw tab 2",
        );
        let tab2 = screen_text(&terminal);
        for m in &mandates {
            assert!(
                tab2.contains(&m.short_full),
                "6-seat Tab 2 missing mandate `{}`:\n{tab2}",
                m.short_full
            );
        }
        must_ok(session.handle_key_event(key('4'), vp), "6-seat tab 4");
        must_ok(session.handle_key_event(key('e'), vp), "6-seat export");
        assert!(!seal_path.exists());
        let exported = must_ok(
            SeasonReplayLog::from_club_json_slice(&must_ok(std::fs::read(&replay_path), "read")),
            "verify 6-seat exported replay",
        );
        assert_eq!(exported.turns.len(), log.turns.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assert_buffer_no_color(terminal: &Terminal<TestBackend>, label: &str) {
        let buf = terminal.backend().buffer();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                assert_eq!(
                    cell.fg,
                    Color::Reset,
                    "{label}: cell ({x},{y}) `{}` leaked fg={:?}",
                    cell.symbol(),
                    cell.fg
                );
                assert_eq!(
                    cell.bg,
                    Color::Reset,
                    "{label}: cell ({x},{y}) `{}` leaked bg={:?}",
                    cell.symbol(),
                    cell.bg
                );
            }
        }
    }

    fn assert_no_box_chars(text: &str, label: &str) {
        for ch in ['┌', '─', '┐', '│', '└', '┘', '├', '┤', '┬', '┴', '┼'] {
            assert!(
                !text.contains(ch),
                "{label}: unexpected box-drawing char `{ch}` in linear screen-reader frame:\n{text}"
            );
        }
    }

    #[test]
    fn no_color_suppresses_every_ratatui_cell_color_with_glyph_pairings_snapshot() {
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "test backend");

        // 1. Lobby with NO_COLOR + refusal alert banner.
        let mut lobby = LobbyHostSession::new(LobbyCliOverrides {
            no_color: true,
            ..LobbyCliOverrides::default()
        });
        lobby.state_mut().set_untimed(true);
        let _ = lobby.validate_and_start(TableId(81_991), 7, None);
        lobby.handle_key_event(key_code(SeatKeyCode::Down), vp);
        lobby.handle_key_event(key(' '), vp); // toggle S0 to ClubBot -> NO_HUMAN_SEATS refusal
        let _ = lobby.validate_and_start(TableId(81_991), 7, None);
        must_ok(
            terminal.draw(|f| lobby.render_frame(f)),
            "draw no-color lobby",
        );
        assert_buffer_no_color(&terminal, "Lobby");
        let lobby_screen = screen_text(&terminal);
        assert!(lobby_screen.contains("▼ REFUSED [NO_HUMAN_SEATS]"));
        assert!(lobby_screen.contains("--no-color / NO_COLOR"));

        // Fix seat 0 back to Human and start.
        lobby.handle_key_event(key(' '), vp);
        let mut session = must_ok(
            lobby.validate_and_start(TableId(81_991), 7, None),
            "start no-color table",
        );
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw curtain")),
            "draw curtain",
        );
        assert_buffer_no_color(&terminal, "Curtain");
        assert!(screen_text(&terminal).contains("= PRIVACY CURTAIN"));

        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "curtain space");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw armed curtain")),
            "draw armed curtain",
        );
        assert_buffer_no_color(&terminal, "Armed Curtain");
        assert!(screen_text(&terminal).contains("▲ HAND-OFF ARMED"));

        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "curtain enter",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key('p'), vp), "run what-if");
        session.record_scrubbed_host_error("CANCEL_LOCKED", "Phase-1 cancel lock is active");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw turn no_color")),
            "draw turn no_color",
        );
        assert_buffer_no_color(&terminal, "Turn");
        let turn_buf = screen_text(&terminal);
        assert!(turn_buf.contains("[OPEN BOOK]"));
        assert!(turn_buf.contains("▼ REFUSED [CANCEL_LOCKED]"));
        assert!(turn_buf.contains("Preview T1 S0:"));
    }

    #[test]
    fn screen_reader_end_to_end_multi_seat_handoffs_keep_linear_no_box_chars_and_zero_leaks() {
        use league_core::{
            CheckProposal, CreditTier, GradedMandateCard, SealedEvalSeed,
            deal_graded_mandates_with_entropy,
        };

        let ring = dev_ring_table(1);
        let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x41_u8 + i; 32])).collect();
        let eval_seed = must_ok(SealedEvalSeed::try_from_bytes([0x77; 32]), "eval seed");
        let (mut spec, cmap, _deal, eval_seed) = must_ok(
            ring_table_to_table_spec_with_explicit_entropy(
                &ring,
                TableId(81_992),
                &[0, 1, 2, 3],
                [0x11; 32],
                &salts,
                eval_seed,
            ),
            "bridge",
        );
        spec.mandate_deck = vec![
            GradedMandateCard {
                card_id: 1,
                kind: MandateKind::MinActivePartners { min_partners: 1 },
                difficulty_completion_bps: 5_000,
                bonus_equity: 4_000,
            },
            GradedMandateCard {
                card_id: 2,
                kind: MandateKind::MinProjectEquity { target: 25_000 },
                difficulty_completion_bps: 5_000,
                bonus_equity: 5_000,
            },
            GradedMandateCard {
                card_id: 3,
                kind: MandateKind::MinRefinedVariety {
                    distinct_goods: 2,
                    min_each: 1_500,
                },
                difficulty_completion_bps: 5_000,
                bonus_equity: 4_500,
            },
            GradedMandateCard {
                card_id: 4,
                kind: MandateKind::MaintainCleanCredit {
                    min_tier: CreditTier::Aaa,
                },
                difficulty_completion_bps: 5_000,
                bonus_equity: 3_500,
            },
        ];
        let mut chosen = None;
        for b in 1_u8..=255 {
            let (commits, deal) = must_ok(
                deal_graded_mandates_with_entropy(
                    TableId(81_992),
                    4,
                    [b; 32],
                    &salts,
                    &spec.mandate_deck,
                ),
                "deal",
            );
            if matches!(
                deal.seat_reveals[0].mandate.kind,
                MandateKind::MinActivePartners { min_partners: 1 }
            ) {
                spec.dealt_mandate_commits = commits;
                chosen = Some(deal);
                break;
            }
        }
        let deal = must_some(chosen, "distinct deal giving S0 MinActivePartners");
        let mut session = must_ok(
            TuiHostSession::from_explicit_setup(
                spec,
                ring.seed,
                Some(cmap.to_display_map()),
                deal,
                eval_seed,
                53,
            ),
            "explicit setup",
        );
        session.configure_accessibility(true, true);

        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "test backend");

        let obs0 = must_ok(session.build_seat_observation(Seat(0)), "obs0");
        let obs1 = must_ok(session.build_seat_observation(Seat(1)), "obs1");
        let obs2 = must_ok(session.build_seat_observation(Seat(2)), "obs2");
        let obs3 = must_ok(session.build_seat_observation(Seat(3)), "obs3");
        let mandates = [
            mandate_short_marker(must_some(obs0.own_mandate(), "m0").kind),
            mandate_short_marker(must_some(obs1.own_mandate(), "m1").kind),
            mandate_short_marker(must_some(obs2.own_mandate(), "m2").kind),
            mandate_short_marker(must_some(obs3.own_mandate(), "m3").kind),
        ];
        let notes = [
            "S0_PRIVATE_NOTE_ALPHA",
            "S1_PRIVATE_NOTE_BRAVO",
            "S2_PRIVATE_NOTE_CHARLIE",
            "S3_PRIVATE_NOTE_DELTA",
        ];

        // Turn 1: S0 writes private note + draws Check to S1; S1 writes note + stages CheckCash.
        let mut check_id_for_s1: Option<u64> = None;
        let mut resume_digest_armed = false;
        let mut verified_turn2_s0 = false;
        let mut verified_turn2_s1 = false;
        let mut turn2_s1_pbrs = String::new();
        while session.phase() == TurnPhase::TalkAndMarket {
            if session.is_curtain_open() {
                if session.turn() == 2 && !resume_digest_armed {
                    session.activate_resume_digest_if_swept();
                    resume_digest_armed = true;
                }
                let c_full = must_ok(session.build_current_view(vp), "curtain full").plain_text();
                assert!(!c_full.contains("Previously This Season"));
                assert!(!c_full.contains("PBRS cum"));
                assert!(!c_full.contains("Provenance:"));
                for m in &mandates {
                    assert!(!c_full.contains(m));
                }
                for n in &notes {
                    assert!(!c_full.contains(n));
                }
                must_ok(
                    terminal.draw(|f| must_ok(session.render_current_frame(f), "draw sr curtain")),
                    "draw sr curtain",
                );
                assert_buffer_no_color(&terminal, "ScreenReader Curtain");
                assert_no_box_chars(&screen_text(&terminal), "ScreenReader Curtain");

                session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(session.handle_key_event(key(' '), vp), "space");
                must_ok(
                    session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "enter",
                );
                session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            } else if let Some(active) = session.active_human_seat() {
                let s_idx = usize::from(active.0);
                if session.turn() == 1 && session.pass() == PassKind::SubPassA {
                    // Check EDIT NOTES tag in screen-reader mode while entering seat private note.
                    must_ok(session.handle_key_event(key('n'), vp), "enter notes edit");
                    let edit_txt =
                        must_ok(session.build_current_view(vp), "edit view").plain_text();
                    assert!(edit_txt.contains("EDIT NOTES (Enter/Esc done)"));
                    for ch in notes[s_idx].chars() {
                        must_ok(session.handle_key_event(key(ch), vp), "type note");
                    }
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                        "finish note",
                    );

                    if active == Seat(0) {
                        must_ok(
                            session.apply_seat_intent(
                                Seat(0),
                                SeatIntent::submit_market_action(MarketAction::CreateCheck {
                                    seat: 0,
                                    check: CheckProposal {
                                        payee: 1,
                                        asset: AssetId::Cred,
                                        send_max: 500,
                                        deliver_min: 100,
                                        due_turn: 1,
                                        expiration_turn: 5,
                                    },
                                }),
                            ),
                            "S0 creates Check to S1",
                        );
                        let obs_after = must_ok(session.build_seat_observation(Seat(0)), "obs c");
                        check_id_for_s1 = obs_after.checks.keys().copied().next();
                    }
                } else if session.turn() == 1
                    && session.pass() == PassKind::SubPassB
                    && active == Seat(1)
                    && let Some(cid) = check_id_for_s1.take()
                {
                    must_ok(
                        session.apply_seat_intent(
                            Seat(1),
                            SeatIntent::update_bundle(BundleDraftAction::StageCheckCash(cid)),
                        ),
                        "S1 stages CheckCash",
                    );
                }

                if session.turn() == 2
                    && session.pass() == PassKind::SubPassA
                    && active == Seat(1)
                    && !verified_turn2_s1
                {
                    must_ok(
                        session.handle_key_event(key_code(SeatKeyCode::Down), vp),
                        "sr down scroll",
                    );
                    let full_s1 =
                        must_ok(session.build_current_view(vp), "t2 s1 full").plain_text();
                    assert!(full_s1.contains("Previously This Season (Turns T1..=T1, 1 swept)"));
                    assert!(full_s1.contains("Seat S1: PBRS cum "));
                    assert!(!full_s1.contains("Seat S0: PBRS cum "));
                    assert!(full_s1.contains(notes[1]));
                    assert!(full_s1.contains(&mandates[1]));
                    assert!(!full_s1.contains("Provenance:"));
                    for other in [0_usize, 2, 3] {
                        assert!(!full_s1.contains(notes[other]));
                        assert!(!full_s1.contains(&mandates[other]));
                    }
                    if let Some(p_line) = full_s1.lines().find(|l| l.contains("Seat S1: PBRS cum "))
                    {
                        turn2_s1_pbrs = p_line.to_owned();
                    }
                    must_ok(
                        terminal
                            .draw(|f| must_ok(session.render_current_frame(f), "draw sr turn 2")),
                        "draw sr turn 2",
                    );
                    assert_buffer_no_color(&terminal, "ScreenReader Turn 2");
                    assert_no_box_chars(&screen_text(&terminal), "ScreenReader Turn 2");
                    verified_turn2_s1 = true;
                } else if session.turn() == 2
                    && session.pass() == PassKind::SubPassA
                    && active == Seat(0)
                    && !verified_turn2_s0
                {
                    let full_s0 =
                        must_ok(session.build_current_view(vp), "t2 s0 full").plain_text();
                    assert!(full_s0.contains("Previously This Season (Turns T1..=T1, 1 swept)"));
                    assert!(full_s0.contains("Seat S0: PBRS cum "));
                    assert!(!full_s0.contains("Seat S1: PBRS cum "));
                    let s0_pbrs_line = full_s0
                        .lines()
                        .find(|l| l.contains("Seat S0: PBRS cum "))
                        .unwrap_or("");
                    assert_ne!(s0_pbrs_line, turn2_s1_pbrs);
                    assert!(full_s0.contains(notes[0]));
                    assert!(full_s0.contains(&mandates[0]));
                    assert!(!full_s0.contains("Provenance:"));
                    for other in 1..4 {
                        assert!(!full_s0.contains(notes[other]));
                        assert!(!full_s0.contains(&mandates[other]));
                    }
                    verified_turn2_s0 = true;
                }
                must_ok(session.handle_key_event(ctrl_key('l'), vp), "handoff");
            }
        }
        assert!(verified_turn2_s0 && verified_turn2_s1);

        // AwaitingMandateReveal standby frames: no mandate, note, digest, or provenance anywhere.
        assert_eq!(session.phase(), TurnPhase::AwaitingMandateReveal);
        for _ in 0..4_usize {
            let r_full = must_ok(session.build_current_view(vp), "reveal full").plain_text();
            assert!(r_full.contains("=== MERCHANT LEAGUE — SESSION STANDBY ==="));
            assert!(r_full.contains("AwaitingMandateReveal"));
            assert!(!r_full.contains("Previously This Season"));
            assert!(!r_full.contains("Provenance:"));
            for m in &mandates {
                assert!(!r_full.contains(m));
            }
            for n in &notes {
                assert!(!r_full.contains(n));
            }
            must_ok(
                terminal.draw(|f| must_ok(session.render_current_frame(f), "draw sr reveal")),
                "draw sr reveal",
            );
            assert_buffer_no_color(&terminal, "ScreenReader Reveal");
            assert_no_box_chars(&screen_text(&terminal), "ScreenReader Reveal");
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "submit reveal",
            );
        }

        assert_eq!(session.phase(), TurnPhase::Completed);
        must_ok(session.handle_key_event(key('2'), vp), "eos tab 2");
        let eos_full = must_ok(session.build_current_view(vp), "eos full").plain_text();
        for m in &mandates {
            assert!(eos_full.contains(m));
        }
        assert!(eos_full.contains("▲ AWARDED +"));
        assert!(
            eos_full.contains("Provenance: active partners 1/1 [S1@T1; target met T1]"),
            "CheckCashed partner provenance missing/mismatched in EndOfSeason:\n{eos_full}"
        );
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw sr eos mandates")),
            "draw sr eos mandates",
        );
        assert_buffer_no_color(&terminal, "ScreenReader EOS Mandates");
        assert_no_box_chars(&screen_text(&terminal), "ScreenReader EOS Mandates");
    }

    #[test]
    fn diplomatic_host_in_process_relay_error_paths_and_script_session_cover_all_branches() {
        let dir = std::env::temp_dir().join(format!("ml_tui_host_diplo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));

        // 1. Alert jargon scrubber removes XRPL/XRP/drops/faucet and raw tec/tem/ter/tef/tel codes.
        let scrubbed = scrub_player_alert_jargon(
            "XRP xrpl drops faucet tecPATH_DRY temBAD_AMOUNT terRETRY tefALREADY telCAN_NOT_QUEUE ok",
        );
        assert!(!scrubbed.contains("XRP"));
        assert!(!scrubbed.contains("xrpl"));
        assert!(!scrubbed.contains("drops"));
        assert!(!scrubbed.contains("faucet"));
        assert!(!scrubbed.contains("tecPATH_DRY"));
        assert!(!scrubbed.contains("temBAD_AMOUNT"));
        assert!(!scrubbed.contains("terRETRY"));
        assert!(!scrubbed.contains("tefALREADY"));
        assert!(!scrubbed.contains("telCAN_NOT_QUEUE"));
        assert!(scrubbed.contains("[ledger]"));
        assert!(scrubbed.contains("[ledger-code]"));
        assert!(scrubbed.ends_with("ok"));

        // 2. parse_script_key_event covers every supported key + invalid key error.
        for ks in [
            "Enter",
            "Esc",
            "Tab",
            "BackTab",
            "Backspace",
            "Up",
            "Down",
            "Left",
            "Right",
            "PageUp",
            "PageDown",
            "Home",
            "F2",
            "F3",
            "F6",
            "Space",
            "Ctrl+u",
            "ctrl+c",
            "4",
        ] {
            assert!(parse_script_key_event(ks).is_ok(), "expected Ok for `{ks}`");
        }
        assert!(parse_script_key_event("UnknownKey").is_err());

        // 3. TuiHostSession in-process coordinator: auto-configure, error branches, local release + poll.
        let mut session = must_ok(
            TuiHostSession::from_standard_setup(TableId(88_701), 4, 2, 7),
            "setup 2 human",
        );
        must_ok(
            session.advance_bots_without_curtain(),
            "advance without curtain",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::open_ledger_drawer()),
            "open drawer",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::close_ledger_drawer()),
            "close drawer",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::open_help_modal()),
            "open help modal",
        );
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.help_open()),
            Some(true)
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::close_help_modal()),
            "close help modal",
        );
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.help_open()),
            Some(false)
        );
        let bad_missing = SeatIntent {
            kind: SeatIntentKind::SendWhisper,
            market_action: None,
            bundle_action: None,
            what_if: None,
            whisper: None,
        };
        assert!(session.apply_seat_intent(Seat(0), bad_missing).is_err());

        let invalid_hdr = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(0),
                whole_units: 0,
                unit_price_cred: 1_000,
                domain_id: None,
            },
            body: "bad zero units".to_owned(),
        });
        must_ok(
            session.apply_seat_intent(Seat(0), invalid_hdr),
            "invalid header sets desk status",
        );

        let valid_send = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(0),
                whole_units: 2,
                unit_price_cred: 1_200,
                domain_id: None,
            },
            body: "Two raw units at 1200.".to_owned(),
        });
        must_ok(
            session.apply_seat_intent(Seat(0), valid_send.clone()),
            "first local send succeeds",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), valid_send),
            "duplicate local send sets rejected status cleanly",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::release_whisper_tick()),
            "local release tick",
        );
        session.poll_whisper_inbox();
        assert_eq!(
            session.local_delivered_whispers.get(&1).map_or(0, Vec::len),
            1
        );
        assert!(
            session
                .configure_diplomacy(Some(&dir), Some("https://127.0.0.1:9"), None)
                .is_err()
        );

        // 4. run_scripted_session direct unit calls: invalid seat, missing script, and 6-seat Ok run.
        let mut sink = TuiDiagnosticSink::new(LogLevel::Normal, None);
        assert!(
            run_scripted_session(
                Some(&dir),
                1,
                6,
                None,
                None,
                &dir.join("missing.json"),
                None,
                true,
                true,
                &mut sink,
            )
            .is_err()
        );
        let script_path = dir.join("six_seat_script.json");
        let frames_out = dir.join("six_seat_frames.json");
        must_ok(
            league_relay::write_tui_script_file(
                &script_path,
                &league_relay::TuiScriptSpec {
                    steps: vec![
                        league_relay::TuiScriptOp::Key {
                            key: "4".to_owned(),
                        },
                        league_relay::TuiScriptOp::TypeText {
                            text: "Hi".to_owned(),
                        },
                        league_relay::TuiScriptOp::PollInbox,
                        league_relay::TuiScriptOp::Key {
                            key: "v".to_owned(),
                        },
                        league_relay::TuiScriptOp::Capture {
                            tag: "s4_desk".to_owned(),
                        },
                    ],
                },
            ),
            "write 6-seat script",
        );
        must_ok(
            run_scripted_session(
                Some(&dir),
                88_702,
                4,
                None,
                None,
                &script_path,
                Some(&frames_out),
                true,
                true,
                &mut sink,
            ),
            "run 6-seat scripted session",
        );
        let rep = must_ok(
            league_relay::load_tui_script_report(&frames_out),
            "load 6-seat report",
        );
        assert_eq!(rep.seat, 4);
        assert_eq!(rep.frames.len(), 1);
        assert!(rep.frames[0].text.contains("Diplomatic Desk"));

        // 5. ErrorFormat / LogLevel parse & Display + in-process HTTP client send/tick error paths.
        assert!(ErrorFormat::parse("invalid").is_err());
        assert_eq!(ErrorFormat::Text.as_str(), "text");
        assert_eq!(ErrorFormat::Json.as_str(), "json");
        assert!(LogLevel::parse("invalid").is_err());
        assert_eq!(LogLevel::Silent.to_string(), "silent");
        assert_eq!(LogLevel::Normal.to_string(), "normal");
        assert_eq!(LogLevel::Verbose.to_string(), "verbose");
        assert_eq!(LogLevel::Debug.to_string(), "debug");
        assert_eq!(LogLevel::from_u8(9), LogLevel::Normal);

        let srv = must_ok(
            league_relay::WhisperLoopbackServer::bind_loopback_unregistered(
                TableId(88_703),
                TableMode::Club,
                vec![
                    (0, "Alpha".to_owned()),
                    (1, "Beta".to_owned()),
                    (2, "Gamma".to_owned()),
                    (3, "Delta".to_owned()),
                ],
                0,
            ),
            "start loopback server",
        );
        let mut net_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(88_703), 4, 2, 7),
            "net_sess",
        );
        must_ok(net_sess.advance_bots_without_curtain(), "advance net_sess");
        must_ok(
            net_sess.configure_diplomacy(Some(&dir), Some(srv.base_url()), None),
            "configure net_sess",
        );
        let http_send = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Sell,
                good: league_seat_types::AssetId::Raw(1),
                whole_units: 1,
                unit_price_cred: 900,
                domain_id: None,
            },
            body: "Loopback unit offer.".to_owned(),
        });
        must_ok(
            net_sess.apply_seat_intent(Seat(0), http_send.clone()),
            "http send 1",
        );
        must_ok(
            net_sess.apply_seat_intent(Seat(0), http_send),
            "http dup send rejected status",
        );
        must_ok(
            net_sess.apply_seat_intent(Seat(0), SeatIntent::release_whisper_tick()),
            "http release tick",
        );
        net_sess.poll_whisper_inbox();
        srv.shutdown();
        net_sess.poll_whisper_inbox();
        let relay_down_status = net_sess.whisper_statuses[0]
            .as_ref()
            .unwrap_or_else(|| panic!("expected whisper disconnect status after relay shutdown"));
        assert!(relay_down_status.is_error);
        assert!(
            relay_down_status
                .message
                .contains("Whisper relay unavailable")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_tui_session_covers_connect_views_intents_and_errors() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ml_remote_tui_intents_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir dir");
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "create terminal");

        let mut base_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_101), 4, 1, 7),
            "base sess",
        );
        must_ok(base_sess.advance_bots_without_curtain(), "advance bots");
        let obs0 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0");
        let env0 = league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0.to_public_preview_state(),
            public_forecasts: obs0.public_forecasts.clone(),
            auditor_hints: obs0.auditor_hints().to_vec(),
            public_receipts: obs0.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        };
        let mut rich_env = env0.clone();
        rich_env.preview.seats[0].raw = vec![20 * league_core::UNIT_SCALE; 4];
        rich_env.preview.seats[0].refined = vec![20 * league_core::UNIT_SCALE; 4];
        let obs_rich = must_ok(ClubHost::observe_remote_seat(&rich_env), "rich");
        assert!(
            !select_legal_remote_human_bundle(&obs_rich)
                .converter_runs
                .is_empty()
        );
        let base_snap = league_seat_types::RemoteTableSnapshot {
            table_id: TableId(98_101),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: league_seat_types::TurnClockDisplay::timed(43_200, 43_200),
            seat_submitted_this_turn: false,
            submitted_seat_count: 0,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: league_seat_types::LedgerProofView::default(),
            whisper_inbox: league_seat_types::WhisperInboxSnapshot::default(),
            commodities: None,
            observation: Some(env0),
            end_of_season: None,
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_101),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let mut eos_driver = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_101), 4, 1, 7),
            "eos driver",
        );
        while eos_driver.phase() == TurnPhase::TalkAndMarket {
            if eos_driver.is_curtain_open() {
                eos_driver.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(eos_driver.handle_key_event(key(' '), vp), "space");
                must_ok(
                    eos_driver.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "enter",
                );
                eos_driver.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            }
            must_ok(eos_driver.handle_key_event(ctrl_key('l'), vp), "advance");
        }
        for _ in 0..eos_driver.seat_count() {
            must_ok(
                eos_driver.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "reveal",
            );
        }
        let eos_data = must_ok(
            eos_driver
                .end_of_season
                .as_ref()
                .map(|e| e.data.clone())
                .ok_or("eos"),
            "eos",
        );
        let eos_snap = league_seat_types::RemoteTableSnapshot {
            observation: None,
            end_of_season: Some(eos_data.clone()),
            ..base_snap.clone()
        };
        let mut t2_snap = base_snap.clone();
        if let Some(ref mut obs_t2) = t2_snap.observation {
            obs_t2.preview.turn = 2;
        }
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&base_snap),
            "encode snap",
        );
        let t2_snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&t2_snap),
            "encode t2 snap",
        );
        let eos_snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&eos_snap),
            "encode eos snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let whisper_ok_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let submitted_turn = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let early_advance_on_submit =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let submit_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop_bg = std::sync::Arc::clone(&stop);
        let whisper_bg = std::sync::Arc::clone(&whisper_ok_once);
        let sub_bg = std::sync::Arc::clone(&submitted_turn);
        let early_bg = std::sync::Arc::clone(&early_advance_on_submit);
        let submit_count_bg = std::sync::Arc::clone(&submit_count);
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let server_handle = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).is_err() {
                            continue;
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("");
                        let mut cl = 0usize;
                        let mut saw_read_sig = false;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    cl = v.trim().parse().unwrap_or(0);
                                }
                                if k.trim().eq_ignore_ascii_case("x-game-signature")
                                    && v.trim().len() == 128
                                {
                                    saw_read_sig = true;
                                }
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/join" | "/v1/market-action" => (200, "OK", &snap_bytes),
                            "/v1/state/0" => {
                                if !saw_read_sig {
                                    (401, "Unauthorized", br#"{"error":"missing read sig"}"#)
                                } else if sub_bg.load(std::sync::atomic::Ordering::SeqCst) {
                                    (200, "OK", &eos_snap_bytes)
                                } else {
                                    (200, "OK", &snap_bytes)
                                }
                            }
                            "/v1/submit-turn" => {
                                sub_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                                submit_count_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if early_bg.load(std::sync::atomic::Ordering::SeqCst) {
                                    (200, "OK", &t2_snap_bytes)
                                } else {
                                    (200, "OK", &snap_bytes)
                                }
                            }
                            "/v1/transcript-source/0" => {
                                if !saw_read_sig {
                                    (401, "Unauthorized", br#"{"error":"missing read sig"}"#)
                                } else {
                                    (
                                        200,
                                        "OK",
                                        br#"{"table_id":98101,"perspective_seat":0,"entries":[]}"#,
                                    )
                                }
                            }
                            "/v1/whisper/submit" => {
                                if whisper_bg.swap(false, std::sync::atomic::Ordering::SeqCst) {
                                    (200, "OK", br#"{"accepted":true}"#)
                                } else {
                                    (422, "Unprocessable Entity", br#"{"error":"relay drop"}"#)
                                }
                            }
                            "/v1/replay-bytes" => (409, "Conflict", br#"{"error":"not ready"}"#),
                            _ => (404, "Not Found", b"{}"),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let save0 = dir.join("s0");
        must_ok(std::fs::create_dir_all(&save0), "mkdir s0");
        // Seed resume sidecar so connect() loads notes + resume digest path
        must_ok(
            league_relay::save_remote_resume_state(&save0, TableId(98_101), 0, 0, "prior memo"),
            "save resume",
        );

        assert!(
            RemoteTuiSession::connect(
                &url,
                false,
                0,
                &save0,
                Some(TurnPacePreset::LiveClub),
                false,
                None,
                false,
                false
            )
            .is_err()
        );
        assert!(
            RemoteTuiSession::connect(&url, false, 9, &save0, None, false, None, false, false)
                .is_err()
        );
        assert!(
            RemoteTuiSession::connect(&url, false, 1, &save0, None, false, None, false, false)
                .is_err()
        );

        let mut remote = must_ok(
            RemoteTuiSession::connect(
                &url,
                false,
                0,
                &save0,
                Some(TurnPacePreset::SeasonMode),
                false,
                None,
                true,
                false,
            ),
            "connect s0",
        );
        assert_eq!(remote.active_talk_turn(), Some(1));
        assert!(!remote.seat_submitted_this_turn());
        assert!(remote.metadata_summary().contains("table=98101"));

        // Draw active turn frame + with alert error banner
        must_ok(
            terminal.draw(|f| must_ok(remote.render_current_frame(f), "draw active")),
            "draw active",
        );
        remote.last_error = Some(host_error("TEST_ERR", "test refusal", None));
        must_ok(
            terminal.draw(|f| must_ok(remote.render_current_frame(f), "draw alert")),
            "draw alert",
        );

        let Some(ref env_ref) = remote.snapshot.observation else {
            panic!("missing observation");
        };
        let obs = must_ok(ClubHost::observe_remote_seat(env_ref), "obs");

        // MarketAction missing/wrong seat/valid
        assert!(
            remote
                .apply_remote_intent(
                    &obs,
                    SeatIntent {
                        kind: SeatIntentKind::SubmitMarketAction,
                        market_action: None,
                        bundle_action: None,
                        what_if: None,
                        whisper: None,
                    }
                )
                .is_err()
        );
        let wrong_act = MarketAction::CancelOffer {
            seat: 1,
            offer_id: 1,
        };
        assert!(
            remote
                .apply_remote_intent(&obs, SeatIntent::submit_market_action(wrong_act))
                .is_err()
        );
        let valid_act = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(1),
                amount: league_core::UNIT_SCALE,
                price_per_unit_cred: league_core::UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        };
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::submit_market_action(valid_act)),
            "valid market action",
        );

        // UpdateBundle missing + ClearAll
        assert!(
            remote
                .apply_remote_intent(
                    &obs,
                    SeatIntent {
                        kind: SeatIntentKind::UpdateBundle,
                        market_action: None,
                        bundle_action: None,
                        what_if: None,
                        whisper: None,
                    }
                )
                .is_err()
        );
        must_ok(
            remote.apply_remote_intent(
                &obs,
                SeatIntent::update_bundle(league_seat_types::BundleDraftAction::ClearAll),
            ),
            "clear bundle",
        );

        // RequestWhatIf missing + valid
        assert!(
            remote
                .apply_remote_intent(
                    &obs,
                    SeatIntent {
                        kind: SeatIntentKind::RequestWhatIf,
                        market_action: None,
                        bundle_action: None,
                        what_if: None,
                        whisper: None,
                    }
                )
                .is_err()
        );
        must_ok(
            remote.apply_remote_intent(
                &obs,
                SeatIntent::request_what_if(HumanWhatIfRequest {
                    seat: 0,
                    market_actions: Vec::new(),
                    cancel_lock_at: None,
                    bundle: SealedOrderBundle::default(),
                    tie_mode: PreviewTieMode::NeutralSeed,
                    assumptions: league_core::CounterpartyAssumptions::default(),
                }),
            ),
            "what if",
        );

        // Modals
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::open_chronicle_modal()),
            "open chronicle",
        );
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::close_chronicle_modal()),
            "close chronicle",
        );
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::open_ledger_drawer()),
            "open drawer",
        );
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::close_ledger_drawer()),
            "close drawer",
        );
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::open_help_modal()),
            "open help modal",
        );
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::close_help_modal()),
            "close help modal",
        );

        // Whisper missing/bad header/over-word-limit/relay 422 + tick 409
        assert!(
            remote
                .apply_remote_intent(
                    &obs,
                    SeatIntent {
                        kind: SeatIntentKind::SendWhisper,
                        market_action: None,
                        bundle_action: None,
                        what_if: None,
                        whisper: None,
                    }
                )
                .is_err()
        );
        must_ok(
            remote.apply_remote_intent(
                &obs,
                SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
                    recipient_seat: 1,
                    header: league_seat_types::IntentHeader::SpotOffer {
                        side: OfferSide::Buy,
                        good: league_seat_types::AssetId::Raw(9),
                        whole_units: 1,
                        unit_price_cred: 1_000,
                        domain_id: None,
                    },
                    body: "bad good index".to_owned(),
                }),
            ),
            "bad header handled as desk status",
        );
        let too_many_words = "word ".repeat(45);
        must_ok(
            remote.apply_remote_intent(
                &obs,
                SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
                    recipient_seat: 1,
                    header: league_seat_types::IntentHeader::SpotOffer {
                        side: OfferSide::Buy,
                        good: league_seat_types::AssetId::Raw(1),
                        whole_units: 1,
                        unit_price_cred: 1_000,
                        domain_id: None,
                    },
                    body: too_many_words,
                }),
            ),
            "over limit handled",
        );
        for w_body in ["valid whisper 200 ok", "valid whisper hits 422"] {
            must_ok(
                remote.apply_remote_intent(
                    &obs,
                    SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
                        recipient_seat: 1,
                        header: league_seat_types::IntentHeader::SpotOffer {
                            side: OfferSide::Buy,
                            good: league_seat_types::AssetId::Raw(1),
                            whole_units: 1,
                            unit_price_cred: 1_000,
                            domain_id: None,
                        },
                        body: w_body.to_owned(),
                    }),
                ),
                "whisper send 200 then 422",
            );
        }
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::release_whisper_tick()),
            "tick intent refreshes inbox without HTTP trigger",
        );

        // Phase-restricted intents during TalkAndMarket + pre-condition errors + Quit
        assert!(
            remote
                .apply_remote_intent(&obs, SeatIntent::export_transcript())
                .is_err()
        );
        assert!(remote.export_replay().is_err());
        assert!(remote.export_transcript(None).is_err());
        must_ok(
            remote.apply_remote_intent(
                &obs,
                SeatIntent {
                    kind: SeatIntentKind::Quit,
                    market_action: None,
                    bundle_action: None,
                    what_if: None,
                    whisper: None,
                },
            ),
            "quit intent",
        );
        assert!(remote.quit_requested());

        // Standby view & EndOfSeason view with alert banner and Transcript path
        remote.quit_requested = false;
        remote.snapshot.observation = None;
        remote.snapshot.end_of_season = None;
        assert!(remote.submit_turn().is_err());
        must_ok(
            terminal.draw(|f| must_ok(remote.render_current_frame(f), "draw standby")),
            "draw standby",
        );
        must_ok(
            remote.handle_key_event(ctrl_key('c'), vp),
            "ctrl-c quit from standby",
        );
        assert!(remote.quit_requested());
        remote.quit_requested = false;
        must_ok(remote.handle_key_event(key('q'), vp), "quit from standby");
        assert!(remote.quit_requested());

        // Interactive RemoteTuiSession with `export_transcript_flag = true` auto-exports once
        // when `end_of_season` first arrives via `refresh_state()`.
        submitted_turn.store(true, std::sync::atomic::Ordering::SeqCst);
        let auto_tx_path = dir.join("interactive_auto_tx.json");
        let mut auto_remote = must_ok(
            RemoteTuiSession::connect(
                &url,
                false,
                0,
                &save0,
                Some(TurnPacePreset::SeasonMode),
                true,
                Some(auto_tx_path.clone()),
                false,
                false,
            ),
            "connect auto_remote",
        );
        assert!(!auto_tx_path.exists());
        must_ok(auto_remote.refresh_state(), "refresh_state to eos");
        assert!(auto_remote.is_completed());
        assert!(auto_remote.transcript_exported);
        assert!(auto_tx_path.is_file());
        assert!(auto_remote.terminal_tui_error().is_none());
        submitted_turn.store(false, std::sync::atomic::Ordering::SeqCst);

        remote.snapshot.end_of_season = Some(eos_data);
        remote.transcript_exported = true;
        remote.replay_exported = true;
        must_ok(remote.handle_key_event(key('4'), vp), "eos tab 4");
        // Pressing 'e' fails cleanly against loopback stub 409 and sets last_error
        assert!(remote.handle_key_event(key('e'), vp).is_err());
        must_ok(
            terminal.draw(|f| must_ok(remote.render_current_frame(f), "draw eos error")),
            "draw eos error",
        );

        // Cover run_remote_scripted_session PollInbox + SubmitTurn + WaitTurnAdvance + auto --export-transcript
        let script_p = dir.join("remote_steps.json");
        let frames_p = dir.join("remote_frames.json");
        let tx_out_p = dir.join("optin_tx.json");
        must_ok(
            league_relay::write_tui_script_file(
                &script_p,
                &league_relay::TuiScriptSpec {
                    steps: vec![
                        league_relay::TuiScriptOp::PollInbox,
                        league_relay::TuiScriptOp::SubmitTurn,
                        league_relay::TuiScriptOp::WaitTurnAdvance { timeout_ms: 2_000 },
                        league_relay::TuiScriptOp::Capture {
                            tag: "eos_after_submit".to_owned(),
                        },
                    ],
                },
            ),
            "write remote script",
        );
        let mut sink = TuiDiagnosticSink::new(LogLevel::Normal, None);
        must_ok(
            run_remote_scripted_session(
                &url,
                false,
                0,
                &save0,
                Some(TurnPacePreset::SeasonMode),
                true,
                Some(&tx_out_p),
                &script_p,
                Some(&frames_p),
                false,
                false,
                &mut sink,
            ),
            "run remote scripted steps",
        );
        assert!(tx_out_p.exists());

        // Exercise early-advance SubmitTurn -> WaitTurnAdvance -> SubmitTurn when POST /v1/submit-turn
        // returns Turn 2 directly (4th seat settling Turn 1 early): WaitTurnAdvance must complete
        // immediately for Turn 1 rather than blocking on Turn 2.
        submitted_turn.store(false, std::sync::atomic::Ordering::SeqCst);
        early_advance_on_submit.store(true, std::sync::atomic::Ordering::SeqCst);
        submit_count.store(0, std::sync::atomic::Ordering::SeqCst);
        let early_p = dir.join("early_advance_wait.json");
        must_ok(
            league_relay::write_tui_script_file(
                &early_p,
                &league_relay::TuiScriptSpec {
                    steps: vec![
                        league_relay::TuiScriptOp::SubmitTurn,
                        league_relay::TuiScriptOp::WaitTurnAdvance { timeout_ms: 200 },
                        league_relay::TuiScriptOp::SubmitTurn,
                    ],
                },
            ),
            "write early advance script",
        );
        must_ok(
            run_remote_scripted_session(
                &url, false, 0, &save0, None, false, None, &early_p, None, false, false, &mut sink,
            ),
            "early-advance SubmitTurn followed by WaitTurnAdvance succeeds immediately",
        );
        assert_eq!(submit_count.load(std::sync::atomic::Ordering::SeqCst), 2);
        early_advance_on_submit.store(false, std::sync::atomic::Ordering::SeqCst);

        // Reset stub back to Turn 1 to exercise WaitTurnAdvance timeout and skip_turns / AutoPlay timeout
        submitted_turn.store(false, std::sync::atomic::Ordering::SeqCst);
        let timeout_p = dir.join("timeout_wait.json");
        must_ok(
            league_relay::write_tui_script_file(
                &timeout_p,
                &league_relay::TuiScriptSpec {
                    steps: vec![league_relay::TuiScriptOp::WaitTurnAdvance { timeout_ms: 60 }],
                },
            ),
            "write timeout script",
        );
        assert!(
            run_remote_scripted_session(
                &url, false, 0, &save0, None, false, None, &timeout_p, None, false, false,
                &mut sink,
            )
            .is_err()
        );
        let skip_p = dir.join("skip_autoplay.json");
        must_ok(
            league_relay::write_tui_script_file(
                &skip_p,
                &league_relay::TuiScriptSpec {
                    steps: vec![league_relay::TuiScriptOp::AutoPlayRemoteSeason {
                        skip_turns: vec![1],
                        disconnect_after_submit_turn: None,
                        timeout_ms: 1_000,
                    }],
                },
            ),
            "write skip script",
        );
        assert!(
            run_remote_scripted_session(
                &url, false, 0, &save0, None, false, None, &skip_p, None, false, false, &mut sink,
            )
            .is_err()
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_whisper_relay_advances_turn_window_and_guards_sub_round_255() {
        let dir = std::env::temp_dir().join(format!(
            "ml_local_whisper_turn_advance_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir dir");

        let mut session = must_ok(
            TuiHostSession::from_standard_setup(TableId(88_704), 4, 1, 7),
            "setup 1 human",
        );
        must_ok(
            session.configure_diplomacy(Some(&dir), None, None),
            "configure local relay",
        );
        must_ok(session.advance_bots_without_curtain(), "advance bots");
        assert_eq!(
            session
                .local_whisper_relay
                .as_ref()
                .map(WhisperRelayCoordinator::active_window),
            Some((1, 1))
        );

        let send_t1 = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(0),
                whole_units: 1,
                unit_price_cred: 1_000,
                domain_id: None,
            },
            body: "Turn 1 pending whisper.".to_owned(),
        });
        must_ok(
            session.apply_seat_intent(Seat(0), send_t1),
            "send turn 1 whisper",
        );

        let lock_intent = || SeatIntent {
            kind: SeatIntentKind::LockAndHandOff,
            market_action: None,
            bundle_action: None,
            what_if: None,
            whisper: None,
        };
        must_ok(
            session.apply_seat_intent(Seat(0), lock_intent()),
            "lock pass A",
        );
        session.curtain = None;
        must_ok(
            session.apply_seat_intent(Seat(0), lock_intent()),
            "lock pass B sweep to turn 2",
        );
        session.curtain = None;
        assert_eq!(session.turn(), 2);
        assert_eq!(
            session
                .local_whisper_relay
                .as_ref()
                .map(WhisperRelayCoordinator::active_window),
            Some((2, 1))
        );
        // Turn 1's buffered whisper was flushed cleanly before advancing to (2, 1).
        let t1_delivered = session
            .local_delivered_whispers
            .get(&1)
            .cloned()
            .unwrap_or_default();
        assert_eq!(t1_delivered.len(), 1);
        assert_eq!(t1_delivered[0].turn, 1);

        // Turn 2 whisper stamps `turn: 2` and releases cleanly.
        let send_t2 = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Sell,
                good: league_seat_types::AssetId::Raw(0),
                whole_units: 1,
                unit_price_cred: 1_100,
                domain_id: None,
            },
            body: "Turn 2 stamped whisper.".to_owned(),
        });
        must_ok(
            session.apply_seat_intent(Seat(0), send_t2),
            "send turn 2 whisper",
        );
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::release_whisper_tick()),
            "release turn 2 tick",
        );
        let t2_delivered = session
            .local_delivered_whispers
            .get(&1)
            .cloned()
            .unwrap_or_default();
        assert_eq!(t2_delivered.len(), 2);
        assert_eq!(t2_delivered[1].turn, 2);

        // Guard sub_round == u8::MAX cleanly on ReleaseWhisperTick without silently swallowing error.
        if let Some(coord) = &mut session.local_whisper_relay {
            must_ok(coord.advance_window(2, u8::MAX), "advance to sub_round 255");
        }
        must_ok(
            session.apply_seat_intent(Seat(0), SeatIntent::release_whisper_tick()),
            "tick at 255 handled cleanly",
        );
        let status = session.whisper_statuses[0]
            .as_ref()
            .unwrap_or_else(|| panic!("expected whisper status"));
        assert!(status.is_error);
        assert!(status.message.contains("255"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_poll_backoff_records_errors_recovers_cleanly_and_gates_send_whisper() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering as AtomicOrdering},
        };

        assert_eq!(remote_poll_interval(0), Duration::from_millis(100));
        assert_eq!(remote_poll_interval(1), Duration::from_millis(500));
        assert_eq!(remote_poll_interval(2), Duration::from_secs(1));
        assert_eq!(remote_poll_interval(3), Duration::from_secs(2));
        assert_eq!(remote_poll_interval(6), Duration::from_secs(15));
        assert_eq!(remote_poll_interval(20), Duration::from_secs(15));

        let dir =
            std::env::temp_dir().join(format!("ml_remote_poll_backoff_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save0 = dir.join("s0");
        must_ok(std::fs::create_dir_all(&save0), "mkdir s0");

        let mut base_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_303), 4, 1, 7),
            "base sess",
        );
        must_ok(base_sess.advance_bots_without_curtain(), "advance bots");
        let obs0 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0");
        let env0 = league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0.to_public_preview_state(),
            public_forecasts: obs0.public_forecasts.clone(),
            auditor_hints: obs0.auditor_hints().to_vec(),
            public_receipts: obs0.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        };
        let snap = RemoteTableSnapshot {
            table_id: TableId(98_303),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(43_200, 43_200),
            seat_submitted_this_turn: false,
            submitted_seat_count: 0,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: Some(env0),
            end_of_season: None,
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_303),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&snap),
            "encode snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let fail_mode = Arc::new(AtomicU8::new(0));
        let fail_mode_bg = Arc::clone(&fail_mode);
        let state_hits = Arc::new(AtomicUsize::new(0));
        let state_hits_bg = Arc::clone(&state_hits);
        let whisper_hits = Arc::new(AtomicUsize::new(0));
        let whisper_hits_bg = Arc::clone(&whisper_hits);

        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path.as_str() {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/join" => (200, "OK", &snap_bytes),
                            "/v1/state/0" => {
                                state_hits_bg.fetch_add(1, AtomicOrdering::SeqCst);
                                match fail_mode_bg.load(AtomicOrdering::SeqCst) {
                                    1 => (
                                        503,
                                        "Service Unavailable",
                                        br#"{"error":"relay restart"}"#,
                                    ),
                                    2 => (
                                        401,
                                        "Unauthorized",
                                        br#"{"error":"clock skew","server_unix_ts":1796000000}"#,
                                    ),
                                    _ => (200, "OK", &snap_bytes),
                                }
                            }
                            "/v1/whisper/submit" => {
                                whisper_hits_bg.fetch_add(1, AtomicOrdering::SeqCst);
                                (200, "OK", br#"{"accepted":true}"#)
                            }
                            _ => (404, "Not Found", b"{}"),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let mut remote = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "connect",
        );
        state_hits.store(0, AtomicOrdering::SeqCst);
        let initial_last_poll_at = remote.last_poll_at;

        // Simulate disconnect (`503`): poll attempt fires once when due, then backs off cleanly
        // without overwriting `last_poll_at`.
        fail_mode.store(1, AtomicOrdering::SeqCst);
        remote.last_poll_attempt_at = std::time::Instant::now() - Duration::from_secs(1);
        assert!(matches!(
            remote.refresh_state_if_due(),
            RemotePollOutcome::Failed {
                consecutive_failures: 1,
                ..
            }
        ));
        assert_eq!(state_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(remote.consecutive_poll_failures, 1);
        assert_eq!(remote.last_poll_at, initial_last_poll_at);
        assert!(remote.last_poll_attempt_at > initial_last_poll_at);
        assert!(remote.last_error.is_some());
        assert!(remote.poll_alert_active);

        // Subsequent rapid ticks do NOT hammer fetch_state during backoff.
        for _ in 0..5 {
            assert!(matches!(
                remote.refresh_state_if_due(),
                RemotePollOutcome::NotDue
            ));
        }
        assert_eq!(state_hits.load(AtomicOrdering::SeqCst), 1);

        // 401 CLOCK_SKEW surfaces in last_error and renders in standby view too.
        fail_mode.store(2, AtomicOrdering::SeqCst);
        remote.last_poll_attempt_at = std::time::Instant::now() - Duration::from_secs(2);
        assert!(matches!(
            remote.refresh_state_if_due(),
            RemotePollOutcome::Failed {
                consecutive_failures: 2,
                ..
            }
        ));
        let skew_err = remote
            .last_error
            .as_ref()
            .unwrap_or_else(|| panic!("expected clock skew error"));
        assert_eq!(skew_err.code, "INVALID_SEAT_CONFIG");
        assert!(skew_err.message.contains("CLOCK_SKEW"));
        let saved_obs = remote.snapshot.observation.take();
        let standby_view = must_ok(
            remote.build_current_view(ViewportSize::new(100, 30)),
            "standby view",
        );
        assert!(
            standby_view
                .status_line
                .as_ref()
                .and_then(|s| s.alert.as_ref())
                .is_some()
        );
        remote.snapshot.observation = saved_obs;

        // SendWhisper and ReleaseWhisperTick refuse cleanly while disconnected without submitting.
        fail_mode.store(1, AtomicOrdering::SeqCst);
        let obs_ref = remote
            .snapshot
            .observation
            .as_ref()
            .unwrap_or_else(|| panic!("observation"));
        let obs = must_ok(ClubHost::observe_remote_seat(obs_ref), "observe");
        let send_intent = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(1),
                whole_units: 1,
                unit_price_cred: 1_000,
                domain_id: None,
            },
            body: "Should abort offline.".to_owned(),
        });
        assert!(remote.apply_remote_intent(&obs, send_intent).is_err());
        assert_eq!(whisper_hits.load(AtomicOrdering::SeqCst), 0);
        assert!(
            remote
                .whisper_statuses
                .as_ref()
                .is_some_and(|s| s.is_error && s.message.contains("Cannot send whisper"))
        );
        assert!(
            remote
                .apply_remote_intent(&obs, SeatIntent::release_whisper_tick())
                .is_err()
        );
        assert!(
            remote
                .whisper_statuses
                .as_ref()
                .is_some_and(|s| s.is_error && s.message.contains("refresh failed"))
        );

        // Server recovers (`fail_mode = 0`): next due poll clears alert, resets backoff, and
        // updates `last_poll_at` inside `sync_from_snapshot`.
        fail_mode.store(0, AtomicOrdering::SeqCst);
        remote.last_poll_attempt_at = std::time::Instant::now() - Duration::from_secs(20);
        assert!(matches!(
            remote.refresh_state_if_due(),
            RemotePollOutcome::UpToDate {
                recovered_from_failures: 4
            }
        ));
        assert_eq!(remote.consecutive_poll_failures, 0);
        assert!(remote.last_poll_at > initial_last_poll_at);
        assert!(remote.last_error.is_none());
        assert!(!remote.poll_alert_active);

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn curtain_lift_preserves_whisper_inbox_and_advance_refreshes_remote_whisper_relay() {
        let dir =
            std::env::temp_dir().join(format!("ml_curtain_whisper_restore_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir dir");

        let srv = must_ok(
            league_relay::WhisperLoopbackServer::bind_loopback_unregistered(
                TableId(88_901),
                TableMode::Club,
                vec![
                    (0, "GuildSeat0".to_owned()),
                    (1, "GuildSeat1".to_owned()),
                    (2, "GuildSeat2".to_owned()),
                    (3, "GuildSeat3".to_owned()),
                ],
                0,
            ),
            "bind whisper server",
        );
        let peer_ks_dir = dir.join("peer1");
        let mut peer_ks = must_ok(LocalKeyStore::open(&peer_ks_dir), "open peer ks");
        let peer_pub = must_ok(peer_ks.ensure_seat_key(TableId(88_901), 1), "peer key");
        let cli = must_ok(
            WhisperLoopbackClient::connect_loopback(srv.base_url()),
            "connect peer client",
        );
        must_ok(
            cli.register_seat_pubkey(1, Some("GuildSeat1".to_owned()), &peer_pub),
            "register peer seat 1",
        );

        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(88_901), &[0], 7),
            "setup 1 human",
        );
        must_ok(
            session.configure_diplomacy(Some(&dir), Some(srv.base_url()), None),
            "configure diplomacy",
        );

        // Seat 1 delivers whisper #1 to Seat 0 on Turn 1.
        let mut send_peer = |seq: u64, body: &str| {
            let stats = must_ok(cli.fetch_stats(), "fetch stats");
            let env = UnsignedWhisperEnvelope {
                table_id: TableId(88_901),
                turn: stats.turn,
                sub_round: stats.sub_round,
                sender_seat: 1,
                recipient_seat: 0,
                envelope_seq: seq,
                header: league_seat_types::IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: league_seat_types::AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: 1_000,
                    domain_id: None,
                },
                untrusted_body: body.to_owned(),
            };
            let signed = must_ok(peer_ks.sign_whisper(&env), "sign peer whisper");
            must_ok(cli.submit_envelope(&signed), "submit peer whisper");
            must_ok(cli.release_tick(), "release tick");
        };
        send_peer(1, "Whisper one before curtain lift.");
        session.poll_whisper_inbox();
        assert_eq!(session.seat_states[0].whisper_inbox().messages.len(), 1);

        // Lifting Privacy Curtain calls restore_seat_ui_from_host and must keep/refresh inbox!
        let vp = ViewportSize::new(100, 30);
        session.open_curtain_for_seat(Seat(0));
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "lift curtain",
        );
        assert!(!session.is_curtain_open());
        assert_eq!(session.seat_states[0].whisper_inbox().messages.len(), 1);
        assert_eq!(
            session.seat_states[0].whisper_inbox().messages[0].body_escaped,
            "Whisper one before curtain lift."
        );

        // Deliver whisper #2 before Pass B sweep (`advance_after_human_lock`).
        send_peer(2, "Whisper two across turn sweep.");
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(ctrl_key('l'), vp), "lock pass A");
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm pass B curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "lift pass B curtain",
        );
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(
            session.handle_key_event(ctrl_key('l'), vp),
            "lock pass B sweep to Turn 2",
        );
        assert_eq!(session.turn(), 2);
        // advance_after_human_lock refreshed whisper_client AND Turn 2 Curtain lift preserves both!
        assert_eq!(session.seat_states[0].whisper_inbox().messages.len(), 2);
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(session.handle_key_event(key(' '), vp), "arm T2 curtain");
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "lift T2 curtain",
        );
        assert_eq!(session.seat_states[0].whisper_inbox().messages.len(), 2);
        assert_eq!(
            session.seat_states[0].whisper_inbox().messages[1].body_escaped,
            "Whisper two across turn sweep."
        );

        // Even if the relay shuts down before Curtain lift, cached messages survive + error banner shows!
        srv.shutdown();
        session.open_curtain_for_seat(Seat(0));
        session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(
            session.handle_key_event(key(' '), vp),
            "arm offline curtain",
        );
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "lift offline curtain",
        );
        assert_eq!(session.seat_states[0].whisper_inbox().messages.len(), 2);
        assert!(
            session.seat_states[0]
                .whisper_inbox()
                .last_status
                .as_ref()
                .is_some_and(|s| s.is_error && s.message.contains("Whisper relay unavailable"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_export_failures_preserve_error_code_and_surface_banners() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering as AtomicOrdering},
        };

        // 1. TuiError::PostSeasonExportFailed preserves TUI_TRANSCRIPT_EXPORT_FAILED without .seal misattribution.
        let tx_tui_err = TuiError::PostSeasonExportFailed(host_error(
            "TUI_TRANSCRIPT_EXPORT_FAILED",
            "permission denied",
            Some("Check `--save-dir` permissions."),
        ));
        let structured_tx = tx_tui_err.to_structured_error();
        assert_eq!(structured_tx.code, "TUI_TRANSCRIPT_EXPORT_FAILED");
        assert!(!structured_tx.message.contains("replay"));
        assert!(!structured_tx.hint.contains(".seal"));

        // 2. Local TuiHostSession `t` failure records `eos.export_error` and displays banner in Tab 4.
        let dir = std::env::temp_dir().join(format!("ml_tx_export_err_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let local_dir = dir.join("local");
        let remote_dir = dir.join("remote");
        must_ok(std::fs::create_dir_all(&local_dir), "mkdir local");
        must_ok(std::fs::create_dir_all(&remote_dir), "mkdir remote");
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "create terminal");

        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut local_sess, _headless, _) =
            build_explicit_sessions(&ring, TableId(81_639), &[0], deal_seed, [0x77; 32], 67);
        local_sess.enable_autosave(
            local_dir.join("club-81639.save.json"),
            local_dir.join("club-81639.seal"),
        );
        while local_sess.phase() == TurnPhase::TalkAndMarket {
            if local_sess.is_curtain_open() {
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(local_sess.handle_key_event(key(' '), vp), "space");
                must_ok(
                    local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "enter",
                );
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            }
            must_ok(local_sess.handle_key_event(ctrl_key('l'), vp), "advance");
        }
        for _ in 0..local_sess.seat_count() {
            must_ok(
                local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "reveal",
            );
        }
        assert_eq!(local_sess.phase(), TurnPhase::Completed);

        // Block `club-81639.transcript.json` with a directory so ExportTranscript fails cleanly.
        must_ok(
            std::fs::create_dir_all(local_dir.join("club-81639.transcript.json/blocking")),
            "block tx target",
        );
        must_ok(local_sess.handle_key_event(key('4'), vp), "eos tab 4");
        let local_err = must_err(
            local_sess.handle_key_event(key('t'), vp),
            "failing local transcript export must return error",
        );
        assert_eq!(local_err.code, "TUI_TRANSCRIPT_EXPORT_FAILED");
        assert!(local_sess.has_partial_post_season_failure());
        let local_term_err = must_some(local_sess.terminal_tui_error(), "local terminal error");
        assert_eq!(
            local_term_err.to_structured_error().code,
            "TUI_TRANSCRIPT_EXPORT_FAILED"
        );
        must_ok(
            terminal.draw(|f| must_ok(local_sess.render_current_frame(f), "draw local tx err")),
            "draw local tx err",
        );
        let local_screen = screen_text(&terminal);
        assert!(local_screen.contains("Opt-in Export Failed"));
        assert!(local_screen.contains("TUI_TRANSCRIPT_EXPORT_FAILED"));

        // 3. RemoteTuiSession failed transcript export updates effective_end_of_season + banner + code.
        let eos = league_seat_types::EndOfSeasonData {
            table_id: TableId(98_320),
            closed_turn: Turn(32),
            scoreboard: league_core::FinalScoreboard {
                table_id: TableId(98_320),
                closed_turn: 32,
                standings: Vec::new(),
            },
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: league_seat_types::ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let eos_snap = RemoteTableSnapshot {
            table_id: TableId(98_320),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(0, 43_200),
            seat_submitted_this_turn: true,
            submitted_seat_count: 4,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: None,
            end_of_season: Some(eos),
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_320),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 32,
            phase: TurnPhase::Completed,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&eos_snap),
            "encode eos snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("");
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/transcript-source/0" => (
                                500,
                                "Internal Server Error",
                                br#"{"error":"transcript unavailable"}"#,
                            ),
                            _ => (200, "OK", &snap_bytes),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let mut remote = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &remote_dir, None, true, None, false, false),
            "connect remote eos",
        );
        must_ok(remote.handle_key_event(key('4'), vp), "remote eos tab 4");
        let remote_view = must_ok(remote.build_current_view(vp), "remote eos view");
        let remote_text = remote_view.plain_text();
        assert!(
            remote_text.contains("Transcript: Opt-in Export Failed"),
            "view:\n{remote_text}"
        );
        assert!(
            remote_text.contains("TUI_TRANSCRIPT_EXPORT_FAILED"),
            "view:\n{remote_text}"
        );
        let remote_term = must_some(remote.terminal_tui_error(), "remote terminal_tui_error");
        let remote_structured = remote_term.to_structured_error();
        assert_eq!(remote_structured.code, "TUI_TRANSCRIPT_EXPORT_FAILED");
        assert!(!remote_structured.hint.contains(".seal"));

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_session_persists_notes_and_digest_state_without_submitting_turn() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering as AtomicOrdering},
        };

        let dir =
            std::env::temp_dir().join(format!("ml_remote_resume_notes_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save0 = dir.join("s0");
        must_ok(std::fs::create_dir_all(&save0), "mkdir s0");
        let vp = ViewportSize::new(100, 30);

        let mut base_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_310), 4, 1, 7),
            "base sess",
        );
        must_ok(
            base_sess.commit_reveal_and_sweep(&BTreeMap::new()),
            "sweep turn 1",
        );
        let obs0 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0");
        let env0 = league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0.to_public_preview_state(),
            public_forecasts: obs0.public_forecasts.clone(),
            auditor_hints: obs0.auditor_hints().to_vec(),
            public_receipts: obs0.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        };
        let snap = RemoteTableSnapshot {
            table_id: TableId(98_310),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(43_200, 43_200),
            seat_submitted_this_turn: false,
            submitted_seat_count: 0,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: Some(env0),
            end_of_season: None,
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_310),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 2,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&snap),
            "encode snap",
        );
        must_ok(
            base_sess.commit_reveal_and_sweep(&BTreeMap::new()),
            "sweep turn 2",
        );
        let obs0_t3 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0 t3");
        let mut snap_t3 = snap.clone();
        snap_t3.observation = Some(league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0_t3.to_public_preview_state(),
            public_forecasts: obs0_t3.public_forecasts.clone(),
            auditor_hints: obs0_t3.auditor_hints().to_vec(),
            public_receipts: obs0_t3.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        });
        let snap_t3_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&snap_t3),
            "encode snap t3",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let settled_t3 = Arc::new(AtomicBool::new(false));
        let settled_t3_bg = Arc::clone(&settled_t3);
        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("");
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        if path == "/v1/submit-turn" {
                            settled_t3_bg.store(true, AtomicOrdering::SeqCst);
                        }
                        let body = if path == "/v1/table-info" {
                            &info_bytes
                        } else if settled_t3_bg.load(AtomicOrdering::SeqCst) {
                            &snap_t3_bytes
                        } else {
                            &snap_bytes
                        };
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        must_ok(
            league_relay::save_remote_resume_state(&save0, TableId(98_310), 0, 0, ""),
            "seed resume 0 swept",
        );

        let mut r1 = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "connect r1",
        );
        assert!(r1.seat_state.resume_digest_open());

        // Finishing private note edits persists notes while keeping `last_seen_swept_turns == 0`
        // because the resume digest is still open.
        must_ok(r1.handle_key_event(key('n'), vp), "start note edit");
        must_ok(r1.handle_key_event(key('O'), vp), "note O");
        must_ok(r1.handle_key_event(key('k'), vp), "note k");
        must_ok(
            r1.handle_key_event(key_code(SeatKeyCode::Enter), vp),
            "finish note edit",
        );
        let after_note = must_some(
            must_ok(
                league_relay::load_remote_resume_state(&save0, TableId(98_310), 0),
                "load after note",
            ),
            "resume sidecar exists",
        );
        assert_eq!(after_note.vault_notes, "Ok");
        assert_eq!(after_note.last_seen_swept_turns, 0);

        let mut r2 = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "reconnect r2",
        );
        assert_eq!(r2.seat_state.notes_draft(), "Ok");
        assert!(r2.seat_state.resume_digest_open());

        // Dismissing the digest (`d`) updates `last_seen_swept_turns = 1` on disk cleanly.
        must_ok(r2.handle_key_event(key('d'), vp), "dismiss digest");
        assert!(!r2.seat_state.resume_digest_open());
        let after_digest = must_some(
            must_ok(
                league_relay::load_remote_resume_state(&save0, TableId(98_310), 0),
                "load after d",
            ),
            "resume after d",
        );
        assert_eq!(after_digest.vault_notes, "Ok");
        assert_eq!(after_digest.last_seen_swept_turns, 1);

        // Editing mid-note and quitting via Ctrl+C persists partial note on Quit.
        must_ok(r2.handle_key_event(key('n'), vp), "re-enter note edit");
        must_ok(r2.handle_key_event(key('!'), vp), "note !");
        must_ok(r2.handle_key_event(ctrl_key('c'), vp), "ctrl-c quit");
        assert!(r2.quit_requested());
        let after_quit = must_some(
            must_ok(
                league_relay::load_remote_resume_state(&save0, TableId(98_310), 0),
                "load after quit",
            ),
            "resume after quit",
        );
        assert_eq!(after_quit.vault_notes, "Ok!");

        let mut r3 = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "reconnect r3",
        );
        assert_eq!(r3.seat_state.notes_draft(), "Ok!");
        assert!(!r3.seat_state.resume_digest_open());
        let r3_view = must_ok(r3.build_current_view(vp), "r3 same-turn resume view");
        let r3_alert = r3_view
            .status_line
            .as_ref()
            .and_then(|s| s.alert.as_ref())
            .map(ViewRow::plain_text)
            .unwrap_or_default();
        assert!(
            r3_alert.contains("saved vault notes") && !r3_alert.contains("Ok!"),
            "expected safe non-leaking resume notes confirmation: {r3_alert}"
        );

        // When submitting Turn 2 settles Turn 2 inline into Turn 3 (`2` receipts) and the seat
        // disconnects immediately (`persist_resume_state`), `last_seen_swept_turns` stays `1` so
        // reconnecting opens `"Previously This Season"` for the unseen Turn-2 sweep.
        must_ok(r3.submit_turn(), "submit turn 2 as final seat");
        must_ok(r3.persist_resume_state(), "persist on immediate disconnect");
        let after_inline_sweep = must_some(
            must_ok(
                league_relay::load_remote_resume_state(&save0, TableId(98_310), 0),
                "load after inline sweep disconnect",
            ),
            "resume after inline sweep",
        );
        assert_eq!(after_inline_sweep.last_seen_swept_turns, 1);

        let r4 = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "reconnect r4 after unseen inline sweep",
        );
        assert!(r4.seat_state.resume_digest_open());

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_session_propagates_screen_reader_no_color_submitted_badge_and_poll_alert_persistence()
    {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU8, Ordering as AtomicOrdering},
        };

        let dir =
            std::env::temp_dir().join(format!("ml_remote_sr_status_alert_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let save0 = dir.join("s0");
        must_ok(std::fs::create_dir_all(&save0), "mkdir s0");
        let vp = ViewportSize::new(100, 30);

        let mut base_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_311), 4, 1, 7),
            "base sess",
        );
        must_ok(base_sess.advance_bots_without_curtain(), "advance bots");
        let obs0 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0");
        let env0 = league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0.to_public_preview_state(),
            public_forecasts: obs0.public_forecasts.clone(),
            auditor_hints: obs0.auditor_hints().to_vec(),
            public_receipts: obs0.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        };
        let submitted_snap = RemoteTableSnapshot {
            table_id: TableId(98_311),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(43_200, 43_200),
            seat_submitted_this_turn: true,
            submitted_seat_count: 3,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: Some(env0),
            end_of_season: None,
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_311),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&submitted_snap),
            "encode snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let fail_mode = Arc::new(AtomicU8::new(0));
        let fail_mode_bg = Arc::clone(&fail_mode);

        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("");
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/state/0" if fail_mode_bg.load(AtomicOrdering::SeqCst) == 1 => {
                                (503, "Service Unavailable", br#"{"error":"relay offline"}"#)
                            }
                            _ => (200, "OK", &snap_bytes),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let mut remote = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, true, true),
            "connect remote sr+no_color",
        );
        assert!(remote.seat_state.no_color());
        assert!(remote.seat_state.screen_reader());

        let sr_view = must_ok(remote.build_current_view(vp), "sr build view");
        let sr_text = sr_view.plain_text();
        assert!(sr_text.contains("=== MERCHANT LEAGUE: SCREEN READER TURN VIEW ==="));
        assert!(!sr_text.contains('┌'));
        assert!(
            sr_text.contains("Turn bundle submitted — waiting for sweep (3/4 seats ready)"),
            "expected waiting badge in view:\n{sr_text}"
        );

        must_ok(
            remote.handle_key_event(key_code(SeatKeyCode::PageDown), vp),
            "sr PageDown",
        );
        assert!(remote.seat_state.screen_reader_scroll() > 0);

        // Transient poll error persists across navigation keys until sync_from_snapshot recovers.
        fail_mode.store(1, AtomicOrdering::SeqCst);
        remote.last_poll_attempt_at = std::time::Instant::now() - Duration::from_secs(1);
        assert!(matches!(
            remote.refresh_state_if_due(),
            RemotePollOutcome::Failed { .. }
        ));
        assert!(remote.poll_alert_active);
        assert!(remote.last_error.is_some());

        must_ok(
            remote.handle_key_event(key_code(SeatKeyCode::Tab), vp),
            "nav Tab during poll alert",
        );
        must_ok(
            remote.handle_key_event(key_code(SeatKeyCode::Down), vp),
            "nav Down during poll alert",
        );
        assert!(remote.poll_alert_active);
        assert!(remote.last_error.is_some());
        let alert_view = must_ok(remote.build_current_view(vp), "alert view");
        let alert_line = alert_view
            .status_line
            .as_ref()
            .and_then(|s| s.alert.as_ref())
            .map(ViewRow::plain_text)
            .unwrap_or_default();
        assert!(alert_line.contains("REFUSED"), "alert={alert_line}");
        assert!(
            alert_line.contains("retrying in") && alert_line.contains("last sync"),
            "expected poll stall backoff/staleness context: {alert_line}"
        );

        fail_mode.store(0, AtomicOrdering::SeqCst);
        remote.last_poll_attempt_at = std::time::Instant::now() - Duration::from_secs(2);
        assert!(matches!(
            remote.refresh_state_if_due(),
            RemotePollOutcome::UpToDate {
                recovered_from_failures: 1
            }
        ));
        assert!(!remote.poll_alert_active);
        assert!(remote.last_error.is_none());
        let recovered_view = must_ok(remote.build_current_view(vp), "recovered view");
        let recovered_alert = recovered_view
            .status_line
            .as_ref()
            .and_then(|s| s.alert.as_ref())
            .map(ViewRow::plain_text)
            .unwrap_or_default();
        assert!(
            recovered_alert.contains("3/4 seats ready") && recovered_alert.contains("Reconnected"),
            "recovered_alert={recovered_alert}"
        );

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_season_replay_and_interactive_transcript_failures_persist_separately() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering as AtomicOrdering},
        };

        let dir = std::env::temp_dir().join(format!("ml_eos_export_split_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let local_dir = dir.join("local");
        let remote_dir = dir.join("remote");
        must_ok(std::fs::create_dir_all(&local_dir), "mkdir local");
        must_ok(std::fs::create_dir_all(&remote_dir), "mkdir remote");
        let vp = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "create terminal");

        // 1. Local TuiHostSession: failing `t` persists `transcript_export_error` even after `e` succeeds!
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut local_sess, _headless, _) =
            build_explicit_sessions(&ring, TableId(81_649), &[0], deal_seed, [0x77; 32], 67);
        let local_seal = local_dir.join("club-81649.seal");
        local_sess.enable_autosave(local_dir.join("club-81649.save.json"), local_seal.clone());
        while local_sess.phase() == TurnPhase::TalkAndMarket {
            if local_sess.is_curtain_open() {
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(local_sess.handle_key_event(key(' '), vp), "space");
                must_ok(
                    local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                    "enter",
                );
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            }
            must_ok(local_sess.handle_key_event(ctrl_key('l'), vp), "advance");
        }
        for _ in 0..local_sess.seat_count() {
            must_ok(
                local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp),
                "reveal",
            );
        }
        assert_eq!(local_sess.phase(), TurnPhase::Completed);

        let eos_snap_data = must_some(local_sess.end_of_season.as_ref(), "local eos")
            .data
            .clone();
        let replay_json_bytes = must_ok(
            must_some(local_sess.end_of_season.as_ref(), "local eos")
                .replay_log
                .to_json_pretty_bytes(),
            "replay bytes",
        );

        must_ok(
            std::fs::create_dir_all(local_dir.join("club-81649.transcript.json/blocking")),
            "block local tx target",
        );
        must_ok(local_sess.handle_key_event(key('4'), vp), "local tab 4");
        let local_tx_err = must_err(
            local_sess.handle_key_event(key('t'), vp),
            "blocked local transcript fails",
        );
        assert_eq!(local_tx_err.code, "TUI_TRANSCRIPT_EXPORT_FAILED");
        // Now replay export succeeds and wipes .seal, yet transcript failure persists.
        must_ok(
            local_sess.handle_key_event(key('e'), vp),
            "local replay succeeds",
        );
        assert!(!local_seal.exists());
        assert!(local_sess.has_partial_post_season_failure());
        let local_term = must_some(local_sess.terminal_tui_error(), "local term error kept");
        assert_eq!(
            local_term.to_structured_error().code,
            "TUI_TRANSCRIPT_EXPORT_FAILED"
        );
        must_ok(
            terminal.draw(|f| must_ok(local_sess.render_current_frame(f), "draw local split")),
            "draw local split",
        );
        let local_screen = screen_text(&terminal);
        assert!(local_screen.contains("Exported & Verified"));
        assert!(local_screen.contains("Opt-in Export Failed"));
        assert!(local_screen.contains("TUI_TRANSCRIPT_EXPORT_FAILED"));

        // 2. RemoteTuiSession WITHOUT `--export-transcript`: tracks replay_export_error and
        // interactive `t` transcript failures cleanly into `terminal_tui_error()` and Tab 4 UI.
        let eos_snap = RemoteTableSnapshot {
            table_id: TableId(81_649),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(0, 43_200),
            seat_submitted_this_turn: true,
            submitted_seat_count: 4,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: None,
            end_of_season: Some(eos_snap_data),
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(81_649),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: eos_snap
                .end_of_season
                .as_ref()
                .map_or(32, |d| d.closed_turn.0),
            phase: TurnPhase::Completed,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&eos_snap),
            "encode snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let fail_replay = Arc::new(AtomicBool::new(true));
        let fail_replay_bg = Arc::clone(&fail_replay);

        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("");
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/replay-bytes" => {
                                if fail_replay_bg.load(AtomicOrdering::SeqCst) {
                                    (503, "Service Unavailable", br#"{"error":"replay offline"}"#)
                                } else {
                                    (200, "OK", &replay_json_bytes)
                                }
                            }
                            "/v1/transcript-source/0" => (
                                500,
                                "Internal Server Error",
                                br#"{"error":"transcript offline"}"#,
                            ),
                            _ => (200, "OK", &snap_bytes),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let mut remote = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &remote_dir, None, false, None, false, false),
            "connect remote eos no flag",
        );
        must_ok(remote.handle_key_event(key('4'), vp), "remote tab 4");
        let rp_err = must_err(
            remote.handle_key_event(key('e'), vp),
            "remote replay failure",
        );
        assert_eq!(rp_err.code, "TUI_REPLAY_EXPORT_FAILED");
        assert!(remote.replay_export_error.is_some());
        let rp_term = must_some(remote.terminal_tui_error(), "remote replay terminal error");
        assert_eq!(
            rp_term.to_structured_error().code,
            "TUI_REPLAY_EXPORT_FAILED"
        );

        // Navigating across tabs clears `last_error`, yet persistent replay error remains in Tab 4 & alert!
        must_ok(remote.handle_key_event(key('1'), vp), "remote tab 1");
        must_ok(remote.handle_key_event(key('4'), vp), "remote tab 4 back");
        let rp_view = must_ok(remote.build_current_view(vp), "remote replay fail view");
        let rp_text = rp_view.plain_text();
        assert!(
            rp_text.contains("Status: Export Failed"),
            "view:\n{rp_text}"
        );
        assert!(
            rp_text.contains("TUI_REPLAY_EXPORT_FAILED"),
            "view:\n{rp_text}"
        );

        // Retry `e` succeeds cleanly and clears `replay_export_error` & terminal_tui_error.
        fail_replay.store(false, AtomicOrdering::SeqCst);
        must_ok(remote.handle_key_event(key('e'), vp), "remote replay retry");
        assert!(remote.replay_exported);
        assert!(remote.replay_export_error.is_none());
        assert!(remote.terminal_tui_error().is_none());

        // Interactive Tab 4 `t` failure WITHOUT `--export-transcript` also yields exit-3 PostSeasonExportFailed!
        let tx_err = must_err(
            remote.handle_key_event(key('t'), vp),
            "interactive remote tx fail",
        );
        assert_eq!(tx_err.code, "TUI_TRANSCRIPT_EXPORT_FAILED");
        let tx_term = must_some(
            remote.terminal_tui_error(),
            "interactive remote tx terminal error",
        );
        assert_eq!(
            tx_term.to_structured_error().code,
            "TUI_TRANSCRIPT_EXPORT_FAILED"
        );

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bordered_scrollable_panels_render_overflow_badge_and_preserve_quit_status() {
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(81_650), &[0], 61),
            "session",
        );
        let vp_80 = ViewportSize::new(80, 24);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(80, 24)), "tb");
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw 80x24")),
            "draw 80x24",
        );
        let txt_top = screen_text(&terminal);
        assert!(
            txt_top.contains("[1-") && txt_top.contains(" / "),
            "expected bottom-border overflow badge on 80x24:\n{txt_top}"
        );

        // Scroll PrivateDrawer (`F6` once from CenterTabs -> PrivateDrawer, then PageDown) updates range cleanly.
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::F(6)), vp_80),
            "focus drawer",
        );
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::PageDown), vp_80),
            "scroll drawer page down",
        );
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw drawer scrolled")),
            "draw drawer scrolled",
        );
        let txt_scrolled = screen_text(&terminal);
        assert!(
            txt_scrolled.contains("[2-4 / "),
            "expected updated [2-4 / total] overflow badge:\n{txt_scrolled}"
        );

        // Overflow badge preserves `--no-color` (zero fg/bg leakage).
        session.configure_accessibility(true, false);
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw no_color badge")),
            "draw no_color badge",
        );
        assert_buffer_no_color(&terminal, "overflow badge no_color");

        // Disabled tab never stacks DarkGray + DIM, and overlong right status line preserves Ctrl+L:Lock q:Quit.
        let layout = league_seat_types::ScreenLayout::layout_for_viewport(vp_80);
        let view = SeatScreenView {
            layout,
            zones: vec![ViewZonePanel {
                zone: ViewZoneId::CenterTabs,
                panel: ViewPanel {
                    title: Some(ViewLabel::plain("Tabs".to_owned())),
                    alignment: ViewAlign::Left,
                    bordered: true,
                    tabs: Some(ViewTabBar {
                        tabs: vec![
                            ViewTabItem {
                                label: ViewLabel::plain("Active".to_owned()),
                                enabled: true,
                            },
                            ViewTabItem {
                                label: ViewLabel::styled(
                                    "DisabledTab".to_owned(),
                                    ViewStyle::plain().with_fg(ViewColor::DarkGray),
                                ),
                                enabled: false,
                            },
                        ],
                        active_index: 0,
                    }),
                    table: None,
                    rows: vec![ViewRow::from_plain("Body".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
            }],
            status_line: Some(ViewStatusLine {
                alert: None,
                left: vec![ViewSpan::plain("LeftHints".to_owned())],
                right: vec![ViewSpan::plain(format!(
                    "[EDIT WHISPER (Enter/Esc done | Ctrl+U clear)] {} Ctrl+L:Lock q:Quit",
                    "X".repeat(60)
                ))],
                style: ViewStyle::plain(),
            }),
            modal: None,
        };
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &view)),
            "draw status guard",
        );
        let rendered = screen_text(&terminal);
        assert!(
            rendered.contains("Ctrl+L:Lock q:Quit"),
            "missing Lock/Quit suffix:\n{rendered}"
        );
        let buf = terminal.backend().buffer();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                assert!(
                    !(cell.fg == Color::DarkGray && cell.modifier.contains(Modifier::DIM)),
                    "cell ({x},{y}) stacked DarkGray + DIM"
                );
            }
        }
    }

    #[test]
    fn lobby_80x24_and_eos_scroll_totals_match_rendered_rows() {
        let vp_80 = ViewportSize::new(80, 24);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(80, 24)), "tb 80x24");

        // 1. Lobby 80x24 renders complete `Enter:Start | q/Esc:Quit` without mid-word clipping.
        let lobby = LobbyHostSession::new(LobbyCliOverrides::default());
        must_ok(terminal.draw(|f| lobby.render_frame(f)), "draw lobby 80x24");
        let lobby_txt = screen_text(&terminal);
        assert!(
            lobby_txt.contains("Enter:Start") && lobby_txt.contains("q/Esc:Quit"),
            "missing Lobby 80x24 hints:\n{lobby_txt}"
        );
        assert!(
            !lobby_txt.contains("Enter: Sta"),
            "unexpected clipped Lobby hint:\n{lobby_txt}"
        );

        // 2. End-of-Season Scoreboard at max_scroll still draws its last row + `[14 / 14]` (not blank `[15 / 15]`).
        let standings: Vec<league_seat_types::SeatScoreEntry> = (0..6u8)
            .map(|seat| league_seat_types::SeatScoreEntry {
                seat,
                project_equity: 4_000,
                net_asset_equity: 7_000,
                mandate_bonus: 0,
                total_equity: 11_000 - i64::from(seat) * 400,
                credit_tier: league_seat_types::CreditTier::Aaa,
                hard_credit_defaults: 0,
                bond_breaches: 0,
                broken_promises: 0,
                honor_penalties: 0,
            })
            .collect();
        let eos_data = EndOfSeasonData {
            table_id: TableId(81_651),
            closed_turn: Turn(24),
            scoreboard: league_seat_types::FinalScoreboard {
                table_id: TableId(81_651),
                closed_turn: 24,
                standings,
            },
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let mut eos_ui = EndOfSeasonUiState::new();
        for _ in 0..10 {
            eos_ui = league_seat_ui::handle_end_of_season_key(
                &eos_data,
                eos_ui,
                None,
                vp_80,
                key_code(SeatKeyCode::PageDown),
            )
            .state;
        }
        let sb_view = league_seat_ui::render_end_of_season_screen(&eos_data, &eos_ui, None, vp_80);
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &sb_view)),
            "draw scoreboard max_scroll",
        );
        let sb_txt = screen_text(&terminal);
        assert!(
            sb_txt.contains("Rank #6"),
            "Scoreboard max_scroll rendered blank instead of Rank #6:\n{sb_txt}"
        );
        assert!(
            sb_txt.contains("[14 / 14]"),
            "expected [14 / 14] bottom badge at Scoreboard max_scroll:\n{sb_txt}"
        );

        // 3. Tab 4 synced panel.scroll.total reflects host-appended Replay path & error rows (`> 5`).
        let dir = std::env::temp_dir().join(format!("ml_wave21_eos_scroll_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir wave21");
        let ring = dev_ring_table(1);
        let deal_seed = distinct_mandate_deal_seed(&ring, &[0]);
        let (mut local_sess, _headless, _) =
            build_explicit_sessions(&ring, TableId(81_652), &[0], deal_seed, [0x77; 32], 67);
        local_sess.enable_autosave(
            dir.join("club-81652.save.json"),
            dir.join("club-81652.seal"),
        );
        while local_sess.phase() == TurnPhase::TalkAndMarket {
            if local_sess.is_curtain_open() {
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
                must_ok(local_sess.handle_key_event(key(' '), vp_80), "space");
                must_ok(
                    local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp_80),
                    "enter",
                );
                local_sess.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            }
            must_ok(local_sess.handle_key_event(ctrl_key('l'), vp_80), "advance");
        }
        for _ in 0..local_sess.seat_count() {
            must_ok(
                local_sess.handle_key_event(key_code(SeatKeyCode::Enter), vp_80),
                "reveal",
            );
        }
        must_ok(
            std::fs::create_dir_all(dir.join("club-81652.transcript.json/blocking")),
            "block tx",
        );
        must_ok(local_sess.handle_key_event(key('4'), vp_80), "tab 4");
        let _ = local_sess.handle_key_event(key('t'), vp_80);
        let tab4_view = must_ok(local_sess.build_current_view(vp_80), "build tab4 view");
        let tab4_panel = must_some(tab4_view.zone(ViewZoneId::SingleFull), "tab4 panel");
        let tab4_scroll = must_some(tab4_panel.scroll, "tab4 scroll");
        assert_eq!(tab4_scroll.total, tab4_panel.rows.len());
        assert!(tab4_panel.rows.len() > 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_help_modal_key_flow_renders_and_preserves_notes_question_mark() {
        let vp_100 = ViewportSize::new(100, 30);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(100, 30)), "tb 100x30");
        let mut session = must_ok(
            TuiHostSession::from_standard_setup(TableId(81_653), 4, 1, 11),
            "setup 1 human",
        );
        must_ok(session.advance_bots_without_curtain(), "lift curtain");

        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw base")),
            "draw base",
        );
        let base_txt = screen_text(&terminal);
        assert!(base_txt.contains("?:Help"), "missing ?:Help:\n{base_txt}");

        must_ok(session.handle_key_event(key('?'), vp_100), "open help");
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.help_open()),
            Some(true)
        );
        must_ok(
            terminal.draw(|f| must_ok(session.render_current_frame(f), "draw help")),
            "draw help",
        );
        let help_txt = screen_text(&terminal);
        assert!(help_txt.contains("Keybindings & Phase Quick Reference"));
        assert!(help_txt.contains("TalkAndMarket"));

        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::Esc), vp_100),
            "close help",
        );
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.help_open()),
            Some(false)
        );

        must_ok(session.handle_key_event(key('n'), vp_100), "notes edit");
        must_ok(session.handle_key_event(key('?'), vp_100), "type question");
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.help_open()),
            Some(false)
        );
        assert_eq!(
            session.seat_ui_state(Seat(0)).map(|s| s.notes_draft()),
            Some("?")
        );
    }

    #[test]
    fn one_row_panel_renders_selected_table_row_without_header_drop() {
        let mut terminal = must_ok(Terminal::new(TestBackend::new(40, 1)), "tb 40x1");
        let vp = ViewportSize::new(40, 1);
        let view = SeatScreenView {
            layout: league_seat_types::ScreenLayout::layout_for_viewport(vp),
            zones: vec![ViewZonePanel {
                zone: ViewZoneId::SingleFull,
                panel: ViewPanel {
                    title: None,
                    alignment: ViewAlign::Left,
                    bordered: false,
                    tabs: None,
                    table: Some(ViewTable {
                        columns: vec![
                            ViewTableColumn {
                                header: ViewLabel::plain("ColA".to_owned()),
                                width: ViewSizeHint::Fixed(10),
                                alignment: ViewAlign::Left,
                            },
                            ViewTableColumn {
                                header: ViewLabel::plain("ColB".to_owned()),
                                width: ViewSizeHint::Min(10),
                                alignment: ViewAlign::Left,
                            },
                        ],
                        rows: vec![
                            ViewTableRow {
                                cells: vec![
                                    ViewTableCell::plain("ROW_ZERO".to_owned()),
                                    ViewTableCell::plain("first".to_owned()),
                                ],
                                style: ViewStyle::plain(),
                            },
                            ViewTableRow {
                                cells: vec![
                                    ViewTableCell::plain("ROW_ONE".to_owned()),
                                    ViewTableCell::plain("selected".to_owned()),
                                ],
                                style: ViewStyle::plain(),
                            },
                        ],
                        selected_row: Some(1),
                    }),
                    rows: vec![ViewRow::from_plain("PROSE_FALLBACK".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
            }],
            status_line: None,
            modal: None,
        };
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &view)),
            "draw 1-row table",
        );
        let txt = screen_text(&terminal);
        assert!(
            txt.contains("ROW_ONE") && txt.contains("selected"),
            "expected selected table row in 1-row area, got:\n{txt}"
        );
        assert!(
            !txt.contains("PROSE_FALLBACK"),
            "must not drop table for prose fallback at height 1:\n{txt}"
        );
    }

    #[test]
    fn remote_whisper_status_syncs_seat_state_when_offline_and_on_tick() {
        use std::io::{BufRead, BufReader, Write as _};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU8, Ordering as AtomicOrdering},
        };

        let dir = std::env::temp_dir().join(format!(
            "ml_remote_whisper_seat_sync_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let save0 = dir.join("s0");
        must_ok(std::fs::create_dir_all(&save0), "mkdir s0");

        let mut base_sess = must_ok(
            TuiHostSession::from_standard_setup(TableId(98_314), 4, 1, 7),
            "base sess",
        );
        must_ok(base_sess.advance_bots_without_curtain(), "advance bots");
        let obs0 = must_ok(base_sess.host.observe_seat(Seat(0)), "observe s0");
        let env0 = league_seat_types::RemoteSeatObservationEnvelope {
            preview: obs0.to_public_preview_state(),
            public_forecasts: obs0.public_forecasts.clone(),
            auditor_hints: obs0.auditor_hints().to_vec(),
            public_receipts: obs0.public_receipts.clone(),
            mandate_commitment: league_seat_types::DEALT_MANDATE_COMMIT_SENTINEL,
            own_mandate: None,
            own_mandate_salt_hex: None,
        };
        let snap = RemoteTableSnapshot {
            table_id: TableId(98_314),
            seat: 0,
            seat_identity: SeatIdentity::Human,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            clock: TurnClockDisplay::timed(43_200, 43_200),
            seat_submitted_this_turn: false,
            submitted_seat_count: 0,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            ledger_proof: LedgerProofView::default(),
            whisper_inbox: WhisperInboxSnapshot::default(),
            commodities: None,
            observation: Some(env0),
            end_of_season: None,
        };
        let info = league_relay::RemoteTableInfo {
            table_id: TableId(98_314),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
            initial_seat_identities: vec![
                SeatIdentity::Human,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
                SeatIdentity::AiSyndicate,
            ],
        };
        let info_bytes = must_ok(
            league_relay::encode_remote_table_info_json(&info),
            "encode info",
        );
        let snap_bytes = must_ok(
            league_relay::encode_remote_snapshot_json(&snap),
            "encode snap",
        );

        let listener = must_ok(TcpListener::bind("127.0.0.1:0"), "bind");
        let addr = must_ok(listener.local_addr(), "addr");
        must_ok(listener.set_nonblocking(true), "nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let fail_state = Arc::new(AtomicU8::new(0));
        let fail_state_bg = Arc::clone(&fail_state);

        let th = std::thread::spawn(move || {
            while !stop_bg.load(AtomicOrdering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(&stream);
                        let mut req = String::new();
                        if reader.read_line(&mut req).is_err() {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let mut cl = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                cl = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if cl > 0 {
                            let mut buf = vec![0u8; cl];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let (status, reason, body): (u16, &str, &[u8]) = match path.as_str() {
                            "/v1/table-info" => (200, "OK", &info_bytes),
                            "/v1/join" => (200, "OK", &snap_bytes),
                            "/v1/state/0" => {
                                if fail_state_bg.load(AtomicOrdering::SeqCst) == 1 {
                                    (503, "Service Unavailable", br#"{"error":"offline"}"#)
                                } else {
                                    (200, "OK", &snap_bytes)
                                }
                            }
                            _ => (404, "Not Found", b"{}"),
                        };
                        let hdr = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = format!("http://{addr}");
        let mut remote = must_ok(
            RemoteTuiSession::connect(&url, false, 0, &save0, None, false, None, false, false),
            "connect",
        );
        let obs_ref = must_some(remote.snapshot.observation.as_ref(), "observation");
        let obs = must_ok(ClubHost::observe_remote_seat(obs_ref), "observe");

        // 1. Offline /v1/state on SendWhisper syncs seat_state immediately (not just self.whisper_statuses).
        fail_state.store(1, AtomicOrdering::SeqCst);
        let bad_words = "word ".repeat(130);
        let pre_send = SeatIntent::send_whisper(league_seat_types::WhisperDraftPayload {
            recipient_seat: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(1),
                whole_units: 1,
                unit_price_cred: 1_000,
                domain_id: None,
            },
            body: bad_words,
        });
        must_ok(
            remote.apply_remote_intent(&obs, pre_send),
            "pre-send refusal",
        );
        assert!(
            remote
                .seat_state
                .whisper_inbox()
                .last_status
                .as_ref()
                .is_some_and(|s| s.is_error),
            "expected seat_state whisper error status after offline pre-send refusal"
        );

        // 2. Online ReleaseWhisperTick syncs the non-error notice into seat_state immediately after refresh_state().
        fail_state.store(0, AtomicOrdering::SeqCst);
        must_ok(
            remote.apply_remote_intent(&obs, SeatIntent::release_whisper_tick()),
            "release whisper tick",
        );
        assert!(
            remote
                .seat_state
                .whisper_inbox()
                .last_status
                .as_ref()
                .is_some_and(
                    |s| !s.is_error && s.message.contains("Whisper ticks advance automatically")
                ),
            "expected seat_state whisper tick notice immediately after ReleaseWhisperTick"
        );

        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_autosave_on_exit_preserves_mid_pass_notes_and_pending_bundle_across_resume() {
        let dir =
            std::env::temp_dir().join(format!("ml_flush_exit_autosave_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir dir");
        let save_path = dir.join("club-88950.save.json");
        let seal_path = dir.join("club-88950.seal");
        let ring = dev_ring_table_for_seats(1, SeatCount::Four);
        let vp = ViewportSize::new(100, 30);

        {
            let mut session = must_ok(
                TuiHostSession::from_ring_table(&ring, TableId(88_950), &[0], 9),
                "session",
            );
            session.enable_autosave(save_path.clone(), seal_path.clone());

            // Advance into SubPassB, lift Curtain, edit notes and stage a pending bundle, then quit via `q`.
            must_ok(
                session.apply_seat_intent(Seat(0), SeatIntent::lock_and_hand_off()),
                "lock pass a",
            );
            assert_eq!(session.pass(), PassKind::SubPassB);
            assert!(session.is_curtain_open());
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(
                session.handle_key_event(
                    SeatKeyEvent::new(SeatKeyCode::Char(' '), SeatKeyModifiers::NONE),
                    vp,
                ),
                "arm subpass b curtain",
            );
            must_ok(
                session.handle_key_event(
                    SeatKeyEvent::new(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
                    vp,
                ),
                "lift subpass b curtain",
            );
            session.advance_clock(CURTAIN_LIFT_DEAD_TIME);
            must_ok(
                session.handle_key_event(
                    SeatKeyEvent::new(SeatKeyCode::Char('n'), SeatKeyModifiers::NONE),
                    vp,
                ),
                "open note",
            );
            for ch in "EXIT_NOTE_951".chars() {
                must_ok(
                    session.handle_key_event(
                        SeatKeyEvent::new(SeatKeyCode::Char(ch), SeatKeyModifiers::NONE),
                        vp,
                    ),
                    "type note",
                );
            }
            must_ok(
                session.handle_key_event(
                    SeatKeyEvent::new(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
                    vp,
                ),
                "commit note",
            );
            must_ok(
                session.apply_seat_intent(
                    Seat(0),
                    SeatIntent::update_bundle(BundleDraftAction::SetDebtRepaymentCred(555)),
                ),
                "stage bundle",
            );
            must_ok(
                session.handle_key_event(
                    SeatKeyEvent::new(SeatKeyCode::Char('q'), SeatKeyModifiers::NONE),
                    vp,
                ),
                "quit key",
            );
            assert!(session.quit_requested());
            must_ok(session.flush_autosave_on_exit(), "flush autosave on quit");
        }

        let mut resumed = must_ok(
            TuiHostSession::read_save_and_seal(&save_path, &seal_path, None),
            "resume after exit flush",
        );
        resumed.advance_clock(CURTAIN_LIFT_DEAD_TIME);
        must_ok(
            resumed.handle_key_event(
                SeatKeyEvent::new(SeatKeyCode::Char(' '), SeatKeyModifiers::NONE),
                vp,
            ),
            "arm curtain",
        );
        must_ok(
            resumed.handle_key_event(
                SeatKeyEvent::new(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
                vp,
            ),
            "lift curtain",
        );
        assert_eq!(resumed.pass(), PassKind::SubPassB);
        assert_eq!(resumed.seat_notes[0], "EXIT_NOTE_951");
        assert_eq!(
            resumed.seat_ui_state(Seat(0)).map(|s| s.notes_draft()),
            Some("EXIT_NOTE_951")
        );
        assert_eq!(
            resumed
                .pending_bundle(Seat(0))
                .map(|b| b.debt_repayment_cred),
            Some(555)
        );

        // Failure case: blocked save path records TuiError::AutosaveFailed (exit 2) into terminal_tui_error().
        let blocker = dir.join("blocker_file");
        must_ok(std::fs::write(&blocker, b"file"), "write blocker");
        let mut fail_session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(88_951), &[0], 9),
            "fail session",
        );
        fail_session.enable_autosave(
            blocker.join("club-88951.save.json"),
            blocker.join("club-88951.seal"),
        );
        let err = must_err(
            fail_session.flush_autosave_on_exit(),
            "blocked exit autosave",
        );
        assert_eq!(err.code, "TUI_AUTOSAVE_FAILED");
        let tui_err = must_some(fail_session.terminal_tui_error(), "terminal_tui_error");
        assert_eq!(tui_err.exit_code(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_c_status_alert_preserves_help_quit_too_small_wraps_and_whisper_poll_surfaces_across_tabs()
     {
        // 1. Overlong status.alert passes through fit_status_line_to_width and keeps [Focus] + ?:Help q:Quit.
        let vp_80 = ViewportSize::new(80, 24);
        let mut terminal = must_ok(Terminal::new(TestBackend::new(80, 24)), "tb 80x24");
        let layout = league_seat_types::ScreenLayout::layout_for_viewport(vp_80);
        let view = SeatScreenView {
            layout,
            zones: vec![ViewZonePanel {
                zone: ViewZoneId::CenterTabs,
                panel: ViewPanel {
                    title: Some(ViewLabel::plain("Workspace".to_owned())),
                    alignment: ViewAlign::Left,
                    bordered: true,
                    tabs: None,
                    table: None,
                    rows: vec![ViewRow::from_plain("Body".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
            }],
            status_line: Some(ViewStatusLine {
                alert: Some(ViewRow::from_spans(vec![ViewSpan::styled(
                    format!(
                        "▼ REFUSED [RELAY_IO] poll stalled — retrying in 2s (last sync 4s ago): {}",
                        "timeout ".repeat(12)
                    ),
                    ViewStyle::plain().with_fg(ViewColor::Red).bold(),
                )])),
                left: vec![ViewSpan::plain(
                    "1-4:Tabs F6:Zone [/]:Item Adj:+/- e:Draft w(T4):Whisp n:Notes Enter:Ok"
                        .to_owned(),
                )],
                right: vec![ViewSpan::plain(
                    "[Focus: Center] ?:Help Ctrl+L:Lock q:Quit".to_owned(),
                )],
                style: ViewStyle::plain(),
            }),
            modal: None,
        };
        must_ok(
            terminal.draw(|f| draw_screen_view(f, &view)),
            "draw overlong status alert",
        );
        let alert_txt = screen_text(&terminal);
        assert!(
            alert_txt.contains("?:Help q:Quit"),
            "missing ?:Help q:Quit during alert:\n{alert_txt}"
        );
        assert!(
            alert_txt.contains("[Focus: Center]"),
            "missing active focus tag during alert:\n{alert_txt}"
        );
        assert!(
            alert_txt.contains("…"),
            "expected ellipsis truncation for overlong alert:\n{alert_txt}"
        );

        // 2. Narrow too-small view wraps cleanly without clipping dimensions or quit shortcut.
        let ring = dev_ring_table(1);
        let mut narrow_sess = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(88_970), &[0], 17),
            "narrow session",
        );
        must_ok(narrow_sess.advance_bots_without_curtain(), "advance bots");
        let mut narrow_term = must_ok(Terminal::new(TestBackend::new(26, 12)), "tb 26x12");
        must_ok(
            narrow_term.draw(|f| must_ok(narrow_sess.render_current_frame(f), "draw narrow")),
            "draw narrow",
        );
        let narrow_txt = screen_text(&narrow_term);
        assert!(narrow_txt.contains("Merchant League"));
        assert!(narrow_txt.contains("Terminal too small"));
        assert!(
            narrow_txt.contains("26x12"),
            "missing wrapped current dims:\n{narrow_txt}"
        );
        assert!(
            narrow_txt.contains("Quit"),
            "missing wrapped quit hint:\n{narrow_txt}"
        );

        // 3. TuiHostSession whisper poll stall surfaces on Tab 1..3 status.alert and recovers with Reconnected.
        let dir =
            std::env::temp_dir().join(format!("ml_stage_c_whisper_poll_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must_ok(std::fs::create_dir_all(&dir), "mkdir");
        let srv = must_ok(
            league_relay::WhisperLoopbackServer::bind_loopback_unregistered(
                TableId(88_971),
                TableMode::Club,
                vec![
                    (0, "GuildSeat0".to_owned()),
                    (1, "GuildSeat1".to_owned()),
                    (2, "GuildSeat2".to_owned()),
                    (3, "GuildSeat3".to_owned()),
                ],
                0,
            ),
            "bind whisper srv",
        );
        let mut ws_sess = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(88_971), &[0], 19),
            "ws_sess",
        );
        must_ok(ws_sess.advance_bots_without_curtain(), "advance ws_sess");
        must_ok(
            ws_sess.configure_diplomacy(Some(&dir), Some(srv.base_url()), None),
            "configure diplomacy",
        );
        ws_sess.poll_whisper_inbox();
        srv.shutdown();
        ws_sess.poll_whisper_inbox();
        assert!(ws_sess.consecutive_whisper_poll_failures > 0);
        let tab1_stalled = must_ok(ws_sess.build_current_view(vp_80), "tab1 stalled view");
        let stall_alert = tab1_stalled
            .status_line
            .as_ref()
            .and_then(|s| s.alert.as_ref())
            .map(ViewRow::plain_text)
            .unwrap_or_default();
        assert!(
            stall_alert.contains("WHISPER RELAY STALLED") && stall_alert.contains("retrying in"),
            "expected cross-tab whisper stall banner: {stall_alert}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave17_focus_double_borders_modals_and_narrow_buffers_render_unclipped() {
        let vp_100 = ViewportSize::new(100, 30);
        let vp_80 = ViewportSize::new(80, 24);
        let ring = dev_ring_table(1);
        let mut session = must_ok(
            TuiHostSession::from_ring_table(&ring, TableId(88_980), &[0], 21),
            "session",
        );
        must_ok(session.advance_bots_without_curtain(), "lift curtain");
        session.configure_accessibility(true, false);

        let mut term_100 = must_ok(Terminal::new(TestBackend::new(100, 30)), "tb 100x30");
        let double_top_x_coords = |term: &Terminal<TestBackend>| -> Vec<u16> {
            let buf = term.backend().buffer();
            (0..buf.area.width)
                .filter(|&x| buf[(x, 5)].symbol() == "╔")
                .collect()
        };

        // Focus starts on CenterTabs (`0 < x < 70`) under --no-color with BorderType::Double.
        must_ok(
            term_100.draw(|f| must_ok(session.render_current_frame(f), "draw focus center")),
            "draw focus center",
        );
        assert_buffer_no_color(&term_100, "focus double border center");
        let center_x = double_top_x_coords(&term_100);
        assert_eq!(center_x.len(), 1);
        assert!(center_x[0] > 0 && center_x[0] < 70);

        // F6 moves focus -> PrivateDrawer (`x >= 70`), then -> PublicLedger (`x == 0`).
        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::F(6)), vp_100),
            "focus private",
        );
        must_ok(
            term_100.draw(|f| must_ok(session.render_current_frame(f), "draw focus private")),
            "draw focus private",
        );
        assert_buffer_no_color(&term_100, "focus double border private");
        let private_x = double_top_x_coords(&term_100);
        assert_eq!(private_x.len(), 1);
        assert!(private_x[0] >= 70);

        must_ok(
            session.handle_key_event(key_code(SeatKeyCode::F(6)), vp_100),
            "focus ledger",
        );
        must_ok(
            term_100.draw(|f| must_ok(session.render_current_frame(f), "draw focus ledger")),
            "draw focus ledger",
        );
        assert_buffer_no_color(&term_100, "focus double border ledger");
        assert_eq!(double_top_x_coords(&term_100), vec![0]);

        // Modal overlays render BorderType::Double + horizontal padding + unclipped lines at 80x24.
        must_ok(session.handle_key_event(key('?'), vp_80), "open help 80x24");
        let mut term_80 = must_ok(Terminal::new(TestBackend::new(80, 24)), "tb 80x24");
        must_ok(
            term_80.draw(|f| must_ok(session.render_current_frame(f), "draw help top 80x24")),
            "draw help top 80x24",
        );
        let help_top = screen_text(&term_80);
        assert!(help_top.contains('╔') && help_top.contains('╗'));
        assert!(help_top.contains('╚') && help_top.contains('╝'));
        assert!(help_top.contains("1. TalkAndMarket (Sub-Pass A)"));
        assert!(help_top.contains("Verified XRPL Ledger proof drawer modal"));

        for _ in 0..3 {
            must_ok(
                session.handle_key_event(key_code(SeatKeyCode::PageDown), vp_80),
                "scroll help 80x24",
            );
        }
        must_ok(
            term_80.draw(|f| must_ok(session.render_current_frame(f), "draw help bottom 80x24")),
            "draw help bottom 80x24",
        );
        let help_bottom = screen_text(&term_80);
        assert!(help_bottom.contains("Tab 4 whisper (w), notes (n)"));
        assert!(help_bottom.contains("Release whisper tick"));
        assert!(help_bottom.contains("AwaitingMandateReveal"));
    }
}
