#![forbid(unsafe_code)]
//! Loopback Game Mode table client, resume sidecar, and opt-in PII-scrubbed transcript export.
//!
//! `league-tui --join` and `league-relay --join` share this transport module over HTTP/1.1 on
//! loopback only (`127.0.0.1`, `[::1]`, or `localhost`). Raw secrets and personal details stay off
//! transcripts: opt-in transcript export runs [`scrub_personal_details`] deterministically before
//! writing `game-<id>-seat-<seat>.transcript.json` (`ml.transcript.scrubbed.v1`).

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use league_error::scrub_secret_text;
use league_seat_types::{
    MarketAction, RemoteTableSnapshot, SealedOrderBundle, SeatIdentity, TableId, TableMode,
    TurnPacePreset, TurnPhase,
};
use serde::{Deserialize, Serialize};

use crate::error::RelayError;
use crate::keystore::LocalKeyStore;
use crate::whisper_relay::{SignedWhisperEnvelope, SubRoundTickRelease};

/// Domain separator prefixed to `/v1/join` Ed25519 signatures.
pub const REMOTE_JOIN_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-join\0";

/// Domain separator prefixed to `/v1/market-action` Ed25519 signatures.
pub const REMOTE_MARKET_ACTION_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-market-action\0";

/// Domain separator prefixed to `/v1/submit-turn` Ed25519 signatures.
pub const REMOTE_TURN_BUNDLE_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-turn-bundle\0";

/// Schema tag for opt-in scrubbed conversation + seat-note transcript exports.
pub const SCRUBBED_TRANSCRIPT_SCHEMA_VERSION: &str = "ml.transcript.scrubbed.v1";

/// Schema tag for client disconnect/resume sidecar files stored inside `.league/`.
pub const REMOTE_RESUME_SCHEMA_VERSION: &str = "ml.remote-resume.v1";

/// Public discovery metadata returned by `GET /v1/table-info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteTableInfo {
    /// Concrete table identifier.
    pub table_id: TableId,
    /// Table mode (`Game`).
    pub mode: TableMode,
    /// Number of seats at the table (`4..=6`).
    pub seat_count: u8,
    /// Disclosed live identity per seat (`Human` vs `AiSyndicate`, updated on 3-miss AI conversion).
    pub seat_identities: Vec<SeatIdentity>,
    /// Immutable initial identity per seat (`Human` vs native `AiSyndicate`) at table bootstrap.
    #[serde(default)]
    pub initial_seat_identities: Vec<SeatIdentity>,
    /// Active turn-pace preset (`SeasonMode` 12h or `LiveClub` 10m).
    pub preset: TurnPacePreset,
    /// Logical clock scale multiplier (`1` real time, `> 1` scaled).
    pub clock_scale: u32,
    /// Current turn (`1..=32`).
    pub turn: u8,
    /// Current phase (`TalkAndMarket`, `AwaitingMandateReveal`, `Completed`).
    pub phase: TurnPhase,
}

/// Canonical signing payload for `POST /v1/join`.
#[must_use]
pub fn remote_join_signing_bytes(
    table_id: TableId,
    seat: u8,
    claimed_identity: SeatIdentity,
    ed25519_pubkey_hex: &str,
) -> Vec<u8> {
    let id_tag = match claimed_identity {
        SeatIdentity::Human => 0_u8,
        SeatIdentity::AiSyndicate => 1_u8,
    };
    let pub_lower = ed25519_pubkey_hex.to_ascii_lowercase();
    let mut out = Vec::with_capacity(10 + pub_lower.len());
    out.extend_from_slice(&table_id.0.to_be_bytes());
    out.push(seat);
    out.push(id_tag);
    out.extend_from_slice(pub_lower.as_bytes());
    out
}

/// Canonical signing payload for `POST /v1/market-action`.
pub fn remote_market_action_signing_bytes(
    table_id: TableId,
    turn: u8,
    seat: u8,
    seq: u64,
    action: &MarketAction,
) -> Result<Vec<u8>, RelayError> {
    serde_json::to_vec(&(table_id, turn, seat, seq, action)).map_err(|e| {
        RelayError::Usage(format!("failed encoding MarketAction signing payload: {e}"))
    })
}

/// Canonical signing payload for `POST /v1/submit-turn`.
pub fn remote_turn_bundle_signing_bytes(
    table_id: TableId,
    turn: u8,
    seat: u8,
    bundle: &SealedOrderBundle,
) -> Result<Vec<u8>, RelayError> {
    serde_json::to_vec(&(table_id, turn, seat, bundle))
        .map_err(|e| RelayError::Usage(format!("failed encoding bundle signing payload: {e}")))
}

/// Signed join handshake sent to `POST /v1/join`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedJoinRequest {
    /// Target table identifier.
    pub table_id: TableId,
    /// Target zero-based seat index (`0..seat_count`).
    pub seat: u8,
    /// Claimed seat identity (`Human` or disclosed `AiSyndicate`).
    pub claimed_identity: SeatIdentity,
    /// 64-hex Ed25519 verifying key stored in `.league/`.
    pub ed25519_pubkey_hex: String,
    /// 128-hex Ed25519 signature over `REMOTE_JOIN_DOMAIN_TAG || remote_join_signing_bytes(...)`.
    pub signature: String,
}

/// Signed live Phase-1 `MarketAction` request sent to `POST /v1/market-action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedMarketActionRequest {
    /// Target table identifier.
    pub table_id: TableId,
    /// Active turn number (`>= 1`).
    pub turn: u8,
    /// Submitting seat index.
    pub seat: u8,
    /// Strictly monotonic per-seat action sequence (`>= 1`).
    pub seq: u64,
    /// Typed `MarketAction`.
    pub action: MarketAction,
    /// 128-hex Ed25519 signature over `REMOTE_MARKET_ACTION_DOMAIN_TAG || payload`.
    pub signature: String,
}

/// Signed Phase-2 bundle submission sent to `POST /v1/submit-turn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedTurnSubmissionRequest {
    /// Target table identifier.
    pub table_id: TableId,
    /// Active turn number (`>= 1`).
    pub turn: u8,
    /// Submitting seat index.
    pub seat: u8,
    /// Sealed-order bundle staged for this turn.
    pub bundle: SealedOrderBundle,
    /// 128-hex Ed25519 signature over `REMOTE_TURN_BUNDLE_DOMAIN_TAG || payload`.
    pub signature: String,
}

/// One raw transcript record returned to the owning seat before PII scrubbing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptRawEntry {
    /// Turn number.
    pub turn: u8,
    /// Sub-round number (`0` for local seat notes).
    pub sub_round: u8,
    /// Originating seat index.
    pub sender_seat: u8,
    /// Recipient seat index (`None` for local seat notes).
    pub recipient_seat: Option<u8>,
    /// Channel label (`"whisper"` or `"seat_note"`).
    pub channel: String,
    /// Optional typed intent header summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_summary: Option<String>,
    /// Raw text before [`scrub_personal_details`].
    pub text: String,
}

/// Per-seat raw transcript payload returned by `GET /v1/transcript-source/<seat>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteTranscriptSource {
    /// Concrete table identifier.
    pub table_id: TableId,
    /// Perspective seat owning the transcript request.
    pub perspective_seat: u8,
    /// Ordered whispers involving `perspective_seat` (never unrelated third-party whispers).
    pub entries: Vec<TranscriptRawEntry>,
}

/// Per-category counts of redacted personal details across an exported transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedactionSummary {
    /// Email addresses scrubbed -> `[REDACTED_EMAIL]`.
    pub emails_redacted: usize,
    /// Phone numbers scrubbed -> `[REDACTED_PHONE]`.
    pub phones_redacted: usize,
    /// National-ID / SSN / card digit sequences scrubbed -> `[REDACTED_ID]`.
    pub ids_redacted: usize,
    /// Local filesystem / home paths scrubbed -> `[REDACTED_PATH]`.
    pub paths_redacted: usize,
    /// URLs and IPv4 network literals scrubbed -> `[REDACTED_NET]`.
    pub net_redacted: usize,
    /// `@handle` mentions scrubbed -> `[REDACTED_HANDLE]`.
    pub handles_redacted: usize,
    /// Self-identified name phrases scrubbed -> `[REDACTED_NAME]`.
    pub names_redacted: usize,
}

impl RedactionSummary {
    /// Accumulates counts from another [`RedactionSummary`].
    pub fn add_assign(&mut self, other: &Self) {
        self.emails_redacted += other.emails_redacted;
        self.phones_redacted += other.phones_redacted;
        self.ids_redacted += other.ids_redacted;
        self.paths_redacted += other.paths_redacted;
        self.net_redacted += other.net_redacted;
        self.handles_redacted += other.handles_redacted;
        self.names_redacted += other.names_redacted;
    }

    /// Total number of personal-detail occurrences scrubbed.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.emails_redacted
            + self.phones_redacted
            + self.ids_redacted
            + self.paths_redacted
            + self.net_redacted
            + self.handles_redacted
            + self.names_redacted
    }
}

/// One scrubbed entry inside an opt-in [`ExportedTranscriptBundle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrubbedTranscriptEntry {
    /// Turn number.
    pub turn: u8,
    /// Sub-round number (`0` for local seat notes).
    pub sub_round: u8,
    /// Originating seat index.
    pub sender_seat: u8,
    /// Recipient seat index (`None` for local seat notes).
    pub recipient_seat: Option<u8>,
    /// Channel label (`"whisper"` or `"seat_note"`).
    pub channel: String,
    /// Scrubbed typed intent header summary, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_summary: Option<String>,
    /// Scrubbed body text with zero unredacted personal details.
    pub body_scrubbed: String,
}

/// Opt-in exported transcript bundle (`ml.transcript.scrubbed.v1`) with PII scrubbed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportedTranscriptBundle {
    /// Fixed schema version (`ml.transcript.scrubbed.v1`).
    pub schema_version: String,
    /// Explicitly records player opt-in (`true`).
    pub opt_in_confirmed: bool,
    /// Concrete table identifier.
    pub table_id: TableId,
    /// Perspective seat index.
    pub perspective_seat: u8,
    /// Ordered scrubbed transcript entries.
    pub entries: Vec<ScrubbedTranscriptEntry>,
    /// Deterministic counts of personal details scrubbed across all entries.
    pub redaction_summary: RedactionSummary,
}

/// Non-secret client resume state stored in `<save_dir>/.league/table-<id>-seat-<seat>.resume.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClientResumeState {
    /// Fixed schema version (`ml.remote-resume.v1`).
    pub version: String,
    /// Concrete table identifier.
    pub table_id: u64,
    /// Seat index.
    pub seat: u8,
    /// Highest swept turn count previously viewed by this local client.
    pub last_seen_swept_turns: u8,
    /// Local seat scratchpad notes preserved across disconnect/resume.
    pub vault_notes: String,
}

impl fmt::Debug for RemoteClientResumeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteClientResumeState")
            .field("table_id", &self.table_id)
            .field("seat", &self.seat)
            .field("last_seen_swept_turns", &self.last_seen_swept_turns)
            .field("vault_notes", &"<redacted>")
            .finish()
    }
}

/// Scrubs secrets, URLs/IPv4s, home/user paths, emails, SSN/IDs, card digits, phone numbers,
/// `@handle` mentions, and self-identified names deterministically before opt-in transcript export.
#[must_use]
pub fn scrub_personal_details(raw: &str) -> (String, RedactionSummary) {
    let mut summary = RedactionSummary::default();
    let s = scrub_secret_text(raw);
    let s = scrub_urls(&s, &mut summary);
    let s = scrub_user_paths(&s, &mut summary);
    let s = scrub_emails(&s, &mut summary);
    let s = scrub_ipv4_literals(&s, &mut summary);
    let s = scrub_ssn_patterns(&s, &mut summary);
    let s = scrub_phone_numbers(&s, &mut summary);
    let s = scrub_long_digit_sequences(&s, &mut summary);
    let s = scrub_at_handles(&s, &mut summary);
    let s = scrub_name_phrases(&s, &mut summary);
    (s, summary)
}

fn is_url_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',')
}

fn scrub_urls(input: &str, summary: &mut RedactionSummary) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < input.len() {
        let rest = &input[cursor..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let mut end = cursor + if rest.starts_with("https://") { 8 } else { 7 };
            let bytes = input.as_bytes();
            while end < bytes.len() && !is_url_stop(bytes[end]) {
                end += 1;
            }
            while end > cursor && matches!(bytes[end - 1], b'.' | b';') {
                end -= 1;
            }
            out.push_str("[REDACTED_NET]");
            summary.net_redacted += 1;
            cursor = end;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    out
}

fn match_user_path_prefix(rest: &str) -> Option<usize> {
    if rest.starts_with("/home/") {
        return Some(6);
    }
    if rest.starts_with("/Users/") || rest.starts_with("/users/") {
        return Some(7);
    }
    if rest.starts_with("~/") {
        return Some(2);
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 9 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let sep = bytes[2];
        if (sep == b'\\' || sep == b'/')
            && rest[3..].len() >= 6
            && rest[3..8].eq_ignore_ascii_case("users")
            && (bytes.get(8) == Some(&b'\\') || bytes.get(8) == Some(&b'/'))
        {
            return Some(9);
        }
    }
    None
}

fn scrub_user_paths(input: &str, summary: &mut RedactionSummary) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let bytes = input.as_bytes();
    while cursor < input.len() {
        let rest = &input[cursor..];
        let boundary_ok = cursor == 0
            || bytes[cursor - 1].is_ascii_whitespace()
            || matches!(bytes[cursor - 1], b'"' | b'\'' | b'(' | b'[' | b':' | b'=');
        if boundary_ok && let Some(prefix_len) = match_user_path_prefix(rest) {
            let mut end = cursor + prefix_len;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'"' | b'\'' | b')' | b']' | b'>' | b';' | b',')
            {
                end += 1;
            }
            if end > cursor + prefix_len {
                out.push_str("[REDACTED_PATH]");
                summary.paths_redacted += 1;
                cursor = end;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    out
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn scrub_emails(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let mut start = i;
            while start > 0 && is_email_local_byte(bytes[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < bytes.len() && is_email_domain_byte(bytes[end]) {
                end += 1;
            }
            while end > i + 1 && bytes[end - 1] == b'.' {
                end -= 1;
            }
            let local = &input[start..i];
            let domain = &input[i + 1..end];
            let has_valid_domain = domain.contains('.')
                && domain.split('.').all(|seg| !seg.is_empty())
                && domain.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
                });
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if !local.is_empty() && left_ok && right_ok && has_valid_domain {
                spans.push((start, end));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    apply_redaction_spans(
        input,
        &spans,
        "[REDACTED_EMAIL]",
        &mut summary.emails_redacted,
    )
}

fn scrub_ipv4_literals(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let left_ok = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'.');
        if left_ok
            && bytes[i].is_ascii_digit()
            && let Some(end) = parse_ipv4_with_optional_port(input, i)
        {
            spans.push((i, end));
            i = end;
            continue;
        }
        i += 1;
    }
    apply_redaction_spans(input, &spans, "[REDACTED_NET]", &mut summary.net_redacted)
}

fn parse_ipv4_with_optional_port(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut pos = start;
    for oct in 0..4 {
        let d_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() && (pos - d_start) < 3 {
            pos += 1;
        }
        if pos == d_start {
            return None;
        }
        let val: u16 = input[d_start..pos].parse().ok()?;
        if val > 255 {
            return None;
        }
        if oct < 3 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    if pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'.') {
        return None;
    }
    if pos + 1 < bytes.len() && bytes[pos] == b':' && bytes[pos + 1].is_ascii_digit() {
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }
    Some(pos)
}

fn scrub_ssn_patterns(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 11 <= bytes.len() {
        let left_ok = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-');
        let right_ok = i + 11 == bytes.len()
            || (!bytes[i + 11].is_ascii_alphanumeric() && bytes[i + 11] != b'-');
        let slice = &bytes[i..i + 11];
        if left_ok
            && right_ok
            && slice[0..3].iter().all(u8::is_ascii_digit)
            && slice[3] == b'-'
            && slice[4..6].iter().all(u8::is_ascii_digit)
            && slice[6] == b'-'
            && slice[7..11].iter().all(u8::is_ascii_digit)
        {
            spans.push((i, i + 11));
            i += 11;
            continue;
        }
        i += 1;
    }
    apply_redaction_spans(input, &spans, "[REDACTED_ID]", &mut summary.ids_redacted)
}

fn match_phone_span(bytes: &[u8], start: usize) -> Option<usize> {
    let left_ok =
        start == 0 || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'-');
    if !left_ok {
        return None;
    }
    let has_plus = bytes[start] == b'+';
    let mut pos = start;
    if has_plus {
        pos += 1;
        if pos >= bytes.len() || !bytes[pos].is_ascii_digit() {
            return None;
        }
    } else if bytes[pos] == b'(' {
        if pos + 5 >= bytes.len()
            || !bytes[pos + 1..pos + 4].iter().all(u8::is_ascii_digit)
            || bytes[pos + 4] != b')'
        {
            return None;
        }
    } else if !bytes[pos].is_ascii_digit() {
        return None;
    }

    let mut digits = 0usize;
    let mut sep_count = 0usize;
    let mut last_was_sep = false;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b.is_ascii_digit() {
            digits += 1;
            last_was_sep = false;
            pos += 1;
        } else if matches!(b, b'-' | b'.' | b' ' | b'(' | b')') {
            if b == b' '
                && (pos + 1 >= bytes.len()
                    || !(bytes[pos + 1].is_ascii_digit() || bytes[pos + 1] == b'('))
            {
                break;
            }
            if b == b'(' && last_was_sep {
                pos += 1;
                continue;
            }
            if b == b')' {
                pos += 1;
                last_was_sep = true;
                continue;
            }
            if last_was_sep && b != b' ' {
                break;
            }
            sep_count += 1;
            last_was_sep = true;
            pos += 1;
        } else {
            break;
        }
    }
    while pos > start && matches!(bytes[pos - 1], b' ' | b'-' | b'.' | b'(') {
        pos -= 1;
    }
    let right_ok = pos == bytes.len() || !bytes[pos].is_ascii_alphanumeric();
    if right_ok && (10..=15).contains(&digits) && (sep_count >= 2 || has_plus) {
        Some(pos)
    } else {
        None
    }
}

fn scrub_phone_numbers(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'+' | b'(' | b'0'..=b'9')
            && let Some(end) = match_phone_span(bytes, i)
        {
            spans.push((i, end));
            i = end;
            continue;
        }
        i += 1;
    }
    apply_redaction_spans(
        input,
        &spans,
        "[REDACTED_PHONE]",
        &mut summary.phones_redacted,
    )
}

fn scrub_long_digit_sequences(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut pos = i;
            let mut digits = 0usize;
            while pos < bytes.len() {
                if bytes[pos].is_ascii_digit() {
                    digits += 1;
                    pos += 1;
                } else if matches!(bytes[pos], b'-' | b' ')
                    && pos + 1 < bytes.len()
                    && bytes[pos + 1].is_ascii_digit()
                {
                    pos += 1;
                } else {
                    break;
                }
            }
            if (13..=19).contains(&digits)
                && (pos == bytes.len() || !bytes[pos].is_ascii_alphanumeric())
            {
                spans.push((i, pos));
                i = pos;
                continue;
            }
        }
        i += 1;
    }
    apply_redaction_spans(input, &spans, "[REDACTED_ID]", &mut summary.ids_redacted)
}

fn scrub_at_handles(input: &str, summary: &mut RedactionSummary) -> String {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
            {
                end += 1;
            }
            while end > i + 1 && bytes[end - 1] == b'.' {
                end -= 1;
            }
            let handle = &input[i + 1..end];
            let has_alpha_or_underscore =
                handle.bytes().any(|b| b.is_ascii_alphabetic() || b == b'_');
            if handle.len() >= 2 && has_alpha_or_underscore {
                spans.push((i, end));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    apply_redaction_spans(
        input,
        &spans,
        "[REDACTED_HANDLE]",
        &mut summary.handles_redacted,
    )
}

fn scrub_name_phrases(input: &str, summary: &mut RedactionSummary) -> String {
    const PREFIXES: [&str; 3] = ["my name is ", "real name: ", "real name is "];
    let mut current = input.to_owned();
    for prefix in PREFIXES {
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0;
        let lower = current.to_ascii_lowercase();
        while cursor < current.len() {
            if let Some(rel) = lower[cursor..].find(prefix) {
                let hit = cursor + rel;
                let after_prefix = hit + prefix.len();
                out.push_str(&current[cursor..after_prefix]);
                let rest = &current[after_prefix..];
                if rest.starts_with("[REDACTED_") {
                    cursor = after_prefix;
                    continue;
                }
                let mut consumed = 0usize;
                let mut words = 0usize;
                for chunk in rest.split_inclusive(' ') {
                    let word = chunk.trim_end_matches(' ');
                    let clean = word.trim_end_matches([',', '.', ';', '!', '?']);
                    let is_name_word = !clean.is_empty()
                        && clean.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-');
                    if !is_name_word || words >= 3 {
                        break;
                    }
                    consumed += clean.len();
                    words += 1;
                    if clean.len() < word.len() {
                        break;
                    }
                    if chunk.ends_with(' ') && words < 3 {
                        let next_rest = &rest[consumed + 1..];
                        let next_clean = next_rest
                            .split([' ', ',', '.', ';', '!', '?'])
                            .next()
                            .unwrap_or("");
                        let stop_next = matches!(
                            next_clean.to_ascii_lowercase().as_str(),
                            "and" | "or" | "at" | "in" | "on" | "from" | "with"
                        );
                        if !next_clean.is_empty()
                            && !stop_next
                            && next_clean
                                .bytes()
                                .all(|b| b.is_ascii_alphabetic() || b == b'-')
                        {
                            consumed += 1;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                if words > 0 {
                    out.push_str("[REDACTED_NAME]");
                    summary.names_redacted += 1;
                    cursor = after_prefix + consumed;
                    continue;
                }
                cursor = after_prefix;
            } else {
                out.push_str(&current[cursor..]);
                break;
            }
        }
        current = out;
    }
    current
}

fn apply_redaction_spans(
    input: &str,
    spans: &[(usize, usize)],
    replacement: &str,
    counter: &mut usize,
) -> String {
    if spans.is_empty() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    for &(start, end) in spans {
        out.push_str(&input[cursor..start]);
        out.push_str(replacement);
        *counter += 1;
        cursor = end;
    }
    out.push_str(&input[cursor..]);
    out
}

/// Builds an opt-in [`ExportedTranscriptBundle`] by scrubbing every entry in `source` and optional
/// local `Vault` notes via [`scrub_personal_details`].
#[must_use]
pub fn build_scrubbed_transcript_bundle(
    source: &RemoteTranscriptSource,
    extra_local_notes: Option<(u8, &str)>,
) -> ExportedTranscriptBundle {
    let mut summary = RedactionSummary::default();
    let mut entries = Vec::with_capacity(source.entries.len() + 1);
    for entry in &source.entries {
        let header_summary = entry.header_summary.as_deref().map(|hdr| {
            let (clean, s) = scrub_personal_details(hdr);
            summary.add_assign(&s);
            clean
        });
        let (body_scrubbed, s) = scrub_personal_details(&entry.text);
        summary.add_assign(&s);
        entries.push(ScrubbedTranscriptEntry {
            turn: entry.turn,
            sub_round: entry.sub_round,
            sender_seat: entry.sender_seat,
            recipient_seat: entry.recipient_seat,
            channel: entry.channel.clone(),
            header_summary,
            body_scrubbed,
        });
    }
    if let Some((note_turn, note_raw)) = extra_local_notes {
        let trimmed = note_raw.trim();
        if !trimmed.is_empty() {
            let (body_scrubbed, s) = scrub_personal_details(trimmed);
            summary.add_assign(&s);
            entries.push(ScrubbedTranscriptEntry {
                turn: note_turn,
                sub_round: 0,
                sender_seat: source.perspective_seat,
                recipient_seat: None,
                channel: "seat_note".to_owned(),
                header_summary: None,
                body_scrubbed,
            });
        }
    }
    ExportedTranscriptBundle {
        schema_version: SCRUBBED_TRANSCRIPT_SCHEMA_VERSION.to_owned(),
        opt_in_confirmed: true,
        table_id: source.table_id,
        perspective_seat: source.perspective_seat,
        entries,
        redaction_summary: summary,
    }
}

/// Atomically writes a scrubbed opt-in [`ExportedTranscriptBundle`] to `path`.
pub fn write_scrubbed_transcript_file(
    path: &Path,
    bundle: &ExportedTranscriptBundle,
) -> Result<(), RelayError> {
    let mut json = serde_json::to_string_pretty(bundle)
        .map_err(|e| RelayError::Io(format!("failed encoding scrubbed transcript JSON: {e}")))?;
    json.push('\n');
    write_atomic_bytes(path, json.as_bytes())
}

/// Reads and validates an [`ExportedTranscriptBundle`] written by [`write_scrubbed_transcript_file`].
pub fn load_scrubbed_transcript_file(path: &Path) -> Result<ExportedTranscriptBundle, RelayError> {
    let raw = fs::read_to_string(path).map_err(|e| {
        RelayError::Io(format!(
            "failed reading scrubbed transcript {}: {e}",
            path.display()
        ))
    })?;
    let parsed: ExportedTranscriptBundle = serde_json::from_str(&raw).map_err(|e| {
        RelayError::CorruptLog(format!(
            "malformed scrubbed transcript JSON {}: {e}",
            path.display()
        ))
    })?;
    if parsed.schema_version != SCRUBBED_TRANSCRIPT_SCHEMA_VERSION || !parsed.opt_in_confirmed {
        return Err(RelayError::CorruptLog(format!(
            "invalid scrubbed transcript metadata in {}",
            path.display()
        )));
    }
    Ok(parsed)
}

/// Canonical `.league/` path for a remote client's disconnect/resume sidecar.
#[must_use]
pub fn remote_resume_sidecar_path(save_dir: &Path, table_id: TableId, seat: u8) -> PathBuf {
    let base = LocalKeyStore::open(save_dir)
        .map(|s| s.dir().to_path_buf())
        .unwrap_or_else(|_| save_dir.join(".league"));
    base.join(format!("table-{}-seat-{seat}.resume.json", table_id.0))
}

/// Loads `<save_dir>/.league/table-<id>-seat-<seat>.resume.json` if present (`None` when absent).
pub fn load_remote_resume_state(
    save_dir: &Path,
    table_id: TableId,
    seat: u8,
) -> Result<Option<RemoteClientResumeState>, RelayError> {
    let path = remote_resume_sidecar_path(save_dir, table_id, seat);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        RelayError::Io(format!(
            "failed reading remote resume sidecar {}: {e}",
            path.display()
        ))
    })?;
    let parsed: RemoteClientResumeState = serde_json::from_str(&raw).map_err(|e| {
        RelayError::CorruptLog(format!(
            "malformed remote resume sidecar {}: {e}",
            path.display()
        ))
    })?;
    if parsed.version != REMOTE_RESUME_SCHEMA_VERSION
        || parsed.table_id != table_id.0
        || parsed.seat != seat
    {
        return Err(RelayError::CorruptLog(format!(
            "remote resume sidecar metadata mismatch in {}",
            path.display()
        )));
    }
    Ok(Some(parsed))
}

/// Persists non-secret disconnect/resume cursor and local notes into `.league/`.
pub fn save_remote_resume_state(
    save_dir: &Path,
    table_id: TableId,
    seat: u8,
    last_seen_swept_turns: u8,
    vault_notes: &str,
) -> Result<PathBuf, RelayError> {
    let keystore = LocalKeyStore::open(save_dir)?;
    let path = keystore
        .dir()
        .join(format!("table-{}-seat-{seat}.resume.json", table_id.0));
    let state = RemoteClientResumeState {
        version: REMOTE_RESUME_SCHEMA_VERSION.to_owned(),
        table_id: table_id.0,
        seat,
        last_seen_swept_turns,
        vault_notes: vault_notes.to_owned(),
    };
    let mut json = serde_json::to_string_pretty(&state)
        .map_err(|e| RelayError::Io(format!("failed encoding remote resume sidecar: {e}")))?;
    json.push('\n');
    write_atomic_bytes(&path, json.as_bytes())?;
    Ok(path)
}

/// Writes `bytes` to `path` via an atomic temporary file and rename.
pub fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), RelayError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| {
        RelayError::Io(format!(
            "failed creating directory {}: {e}",
            parent.display()
        ))
    })?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.tmp");
    let tmp_path = parent.join(format!(".tmp-{file_name}-{}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RelayError::Io(format!(
            "failed writing {}: {e}",
            tmp_path.display()
        )));
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        RelayError::Io(format!("failed finalizing {}: {e}", path.display()))
    })
}

/// Reads raw file bytes from `path` (used by `league-tui` without pulling `serde_json`).
pub fn read_raw_file_bytes(path: &Path) -> Result<Vec<u8>, RelayError> {
    fs::read(path).map_err(|e| RelayError::Io(format!("failed reading {}: {e}", path.display())))
}

/// Encodes [`RemoteTableInfo`] as JSON bytes for loopback table servers and tests.
pub fn encode_remote_table_info_json(info: &RemoteTableInfo) -> Result<Vec<u8>, RelayError> {
    serde_json::to_vec(info)
        .map_err(|e| RelayError::Io(format!("failed encoding RemoteTableInfo: {e}")))
}

/// Encodes [`RemoteTableSnapshot`] as JSON bytes for loopback table servers and tests.
pub fn encode_remote_snapshot_json(snap: &RemoteTableSnapshot) -> Result<Vec<u8>, RelayError> {
    serde_json::to_vec(snap)
        .map_err(|e| RelayError::Io(format!("failed encoding RemoteTableSnapshot: {e}")))
}

/// Loopback-only HTTP client connecting `league-tui --join` and `league-relay --join` to a
/// [`GameTableSteward`](https://docs.rs/) table server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameTableLoopbackClient {
    base_url: String,
}

impl GameTableLoopbackClient {
    /// Connects after verifying `raw_url` uses `http://` strictly on loopback
    /// (`127.0.0.1`, `[::1]`, or `localhost`).
    pub fn connect_loopback(raw_url: &str) -> Result<Self, RelayError> {
        let trimmed = raw_url.trim().trim_end_matches('/');
        let Some(rest) = trimmed.strip_prefix("http://") else {
            return Err(RelayError::Usage(format!(
                "remote --join URL must start with http:// on loopback only, got '{trimmed}'"
            )));
        };
        let authority = rest.split('/').next().unwrap_or("");
        let is_loopback = authority.starts_with("127.0.0.1:")
            || authority == "127.0.0.1"
            || authority.starts_with("[::1]:")
            || authority == "[::1]"
            || authority.starts_with("localhost:")
            || authority == "localhost";
        if !is_loopback {
            return Err(RelayError::Usage(format!(
                "JOIN_URL_NOT_LOOPBACK: remote --join accepts loopback URLs only, got '{trimmed}'"
            )));
        }
        Ok(Self {
            base_url: trimmed.to_owned(),
        })
    }

    /// Returns the validated loopback base URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn http_agent() -> ureq::Agent {
        ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(10)))
                .build(),
        )
    }

    fn parse_json_text<T: serde::de::DeserializeOwned>(
        status: u16,
        text: &str,
        endpoint: &str,
    ) -> Result<T, RelayError> {
        if status != 200 {
            return Err(map_http_error(status, endpoint, text));
        }
        serde_json::from_str::<T>(text)
            .map_err(|e| RelayError::CorruptLog(format!("invalid JSON from {endpoint}: {e}")))
    }

    /// Fetches public table discovery metadata from `GET /v1/table-info`.
    pub fn fetch_table_info(&self) -> Result<RemoteTableInfo, RelayError> {
        let url = format!("{}/v1/table-info", self.base_url);
        let mut resp = Self::http_agent()
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("loopback /v1/table-info failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback /v1/table-info read failed: {e}")))?;
        Self::parse_json_text(status, &text, "/v1/table-info")
    }

    /// Signs and sends `POST /v1/join` using `(table_id, seat)`'s `.league/` Ed25519 key, returning
    /// `(pubkey_hex, initial_snapshot)`.
    pub fn join_seat(
        &self,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        seat: u8,
        claimed_identity: SeatIdentity,
    ) -> Result<(String, RemoteTableSnapshot), RelayError> {
        let pubkey_hex = keystore.ensure_seat_key(table_id, seat)?;
        let payload = remote_join_signing_bytes(table_id, seat, claimed_identity, &pubkey_hex);
        let signature =
            keystore.sign_domain_bytes(table_id, seat, REMOTE_JOIN_DOMAIN_TAG, &payload)?;
        let req = SignedJoinRequest {
            table_id,
            seat,
            claimed_identity,
            ed25519_pubkey_hex: pubkey_hex.clone(),
            signature,
        };
        let url = format!("{}/v1/join", self.base_url);
        let mut resp = Self::http_agent()
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("loopback /v1/join failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback /v1/join read failed: {e}")))?;
        let snap = Self::parse_json_text(status, &text, "/v1/join")?;
        Ok((pubkey_hex, snap))
    }

    /// Fetches the current [`RemoteTableSnapshot`] for `seat` from `GET /v1/state/<seat>`.
    pub fn fetch_state(&self, seat: u8) -> Result<RemoteTableSnapshot, RelayError> {
        let endpoint = format!("/v1/state/{seat}");
        let url = format!("{}{endpoint}", self.base_url);
        let mut resp = Self::http_agent()
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("loopback {endpoint} failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback {endpoint} read failed: {e}")))?;
        Self::parse_json_text(status, &text, &endpoint)
    }

    /// Signs and submits one Phase-1 [`MarketAction`] via `POST /v1/market-action`.
    pub fn submit_market_action(
        &self,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        turn: u8,
        seat: u8,
        seq: u64,
        action: MarketAction,
    ) -> Result<RemoteTableSnapshot, RelayError> {
        let payload = remote_market_action_signing_bytes(table_id, turn, seat, seq, &action)?;
        let signature = keystore.sign_domain_bytes(
            table_id,
            seat,
            REMOTE_MARKET_ACTION_DOMAIN_TAG,
            &payload,
        )?;
        let req = SignedMarketActionRequest {
            table_id,
            turn,
            seat,
            seq,
            action,
            signature,
        };
        let url = format!("{}/v1/market-action", self.base_url);
        let mut resp = Self::http_agent()
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("loopback /v1/market-action failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback /v1/market-action read failed: {e}")))?;
        Self::parse_json_text(status, &text, "/v1/market-action")
    }

    /// Signs and submits seat `seat`'s Phase-2 [`SealedOrderBundle`] via `POST /v1/submit-turn`.
    pub fn submit_turn_bundle(
        &self,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        turn: u8,
        seat: u8,
        bundle: SealedOrderBundle,
    ) -> Result<RemoteTableSnapshot, RelayError> {
        let payload = remote_turn_bundle_signing_bytes(table_id, turn, seat, &bundle)?;
        let signature =
            keystore.sign_domain_bytes(table_id, seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload)?;
        let req = SignedTurnSubmissionRequest {
            table_id,
            turn,
            seat,
            bundle,
            signature,
        };
        let url = format!("{}/v1/submit-turn", self.base_url);
        let mut resp = Self::http_agent()
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("loopback /v1/submit-turn failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback /v1/submit-turn read failed: {e}")))?;
        Self::parse_json_text(status, &text, "/v1/submit-turn")
    }

    /// Submits one signed whisper envelope to `POST /v1/whisper/submit`.
    pub fn submit_whisper(&self, envelope: &SignedWhisperEnvelope) -> Result<(), RelayError> {
        let url = format!("{}/v1/whisper/submit", self.base_url);
        let mut resp = Self::http_agent()
            .post(&url)
            .send_json(envelope)
            .map_err(|e| RelayError::Io(format!("loopback /v1/whisper/submit failed: {e}")))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        if status == 200 {
            return Ok(());
        }
        Err(map_http_error(status, "/v1/whisper/submit", &body))
    }

    /// Releases the active sub-round tick barrier via `POST /v1/whisper/tick`.
    pub fn release_whisper_tick(&self) -> Result<SubRoundTickRelease, RelayError> {
        let url = format!("{}/v1/whisper/tick", self.base_url);
        let mut resp = Self::http_agent()
            .post(&url)
            .send_empty()
            .map_err(|e| RelayError::Io(format!("loopback /v1/whisper/tick failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback /v1/whisper/tick read failed: {e}")))?;
        Self::parse_json_text(status, &text, "/v1/whisper/tick")
    }

    /// Fetches canonical completed season replay JSON bytes via `GET /v1/replay-bytes`.
    pub fn fetch_replay_bytes(&self) -> Result<Vec<u8>, RelayError> {
        let url = format!("{}/v1/replay-bytes", self.base_url);
        let mut resp = Self::http_agent()
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("loopback /v1/replay-bytes failed: {e}")))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| RelayError::Io(format!("loopback /v1/replay-bytes read failed: {e}")))?;
        if status != 200 {
            let text = String::from_utf8_lossy(&bytes);
            return Err(map_http_error(status, "/v1/replay-bytes", &text));
        }
        Ok(bytes)
    }

    /// Fetches raw whisper entries visible to `seat` for opt-in scrubbed transcript export.
    pub fn fetch_transcript_source(&self, seat: u8) -> Result<RemoteTranscriptSource, RelayError> {
        let endpoint = format!("/v1/transcript-source/{seat}");
        let url = format!("{}{endpoint}", self.base_url);
        let mut resp = Self::http_agent()
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("loopback {endpoint} failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("loopback {endpoint} read failed: {e}")))?;
        Self::parse_json_text(status, &text, &endpoint)
    }
}

fn map_http_error(status: u16, endpoint: &str, body: &str) -> RelayError {
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned());
    let detail = scrub_secret_text(&format!("table {endpoint} ({status}): {msg}"));
    match status {
        400 | 401 | 403 | 409 | 422 => RelayError::SeatConfig(detail),
        _ => RelayError::Io(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_join_urls_are_rejected_fail_closed() {
        for bad in [
            "https://127.0.0.1:8080",
            "http://192.168.1.10:8080",
            "http://example.test:8080",
            "ws://127.0.0.1:8080",
        ] {
            let Err(err) = GameTableLoopbackClient::connect_loopback(bad) else {
                panic!("non-loopback URL must be refused: {bad}");
            };
            assert_eq!(err.code(), "INVALID_USAGE");
        }
        for ok in [
            "http://127.0.0.1:7070/",
            "http://localhost:7070",
            "http://[::1]:7070",
        ] {
            assert!(GameTableLoopbackClient::connect_loopback(ok).is_ok());
        }
    }

    #[test]
    fn scrub_personal_details_redacts_all_planted_synthetic_pii_and_preserves_game_numbers() {
        let win_path = ["C:", "Users", "synth_user", "desk.txt"].join("\\");
        let raw = format!(
            "Proposal: 4 Raw(0) @ 1200 CRED T12. Contact trader.synthetic@example.test, \
             +1-555-019-4821, (555) 019-4821, 555-019-4821, SSN 000-12-3456, \
             card 4111-1111-1111-1111, host-note http://127.0.0.1:9999/secret \
             192.168.1.42 /home/synth_player/notes.txt {win_path} \
             ~/vault_draft @synth_desk and my name is Synthetic Factor."
        );
        let (clean, summary) = scrub_personal_details(&raw);
        for leaked in [
            "trader.synthetic@example.test",
            "555-019-4821",
            "000-12-3456",
            "4111-1111-1111-1111",
            "http://127.0.0.1:9999/secret",
            "192.168.1.42",
            "/home/synth_player",
            "synth_user",
            "~/vault_draft",
            "@synth_desk",
            "Synthetic Factor",
        ] {
            assert!(
                !clean.contains(leaked),
                "leaked PII `{leaked}` in `{clean}`"
            );
        }
        for marker in [
            "[REDACTED_EMAIL]",
            "[REDACTED_PHONE]",
            "[REDACTED_ID]",
            "[REDACTED_NET]",
            "[REDACTED_PATH]",
            "[REDACTED_HANDLE]",
            "[REDACTED_NAME]",
            "4 Raw(0) @ 1200 CRED T12.",
        ] {
            assert!(
                clean.contains(marker),
                "missing expected marker `{marker}` in `{clean}`"
            );
        }
        assert!(summary.emails_redacted >= 1);
        assert!(summary.phones_redacted >= 3);
        assert!(summary.ids_redacted >= 2);
        assert!(summary.net_redacted >= 2);
        assert!(summary.paths_redacted >= 3);
        assert!(summary.handles_redacted >= 1);
        assert!(summary.names_redacted >= 1);
        assert!(summary.total() >= 12);
        let _ =
            scrub_personal_details("Host 10.0.0.1:8080 ver 1.2.3.4.5 +abc (12) +1 (555) 123--4567");
    }

    #[test]
    fn transcript_and_resume_sidecar_round_trip() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let sidecar = save_remote_resume_state(dir.path(), TableId(99), 1, 7, "Note from desk")
            .unwrap_or_else(|e| panic!("save resume: {e}"));
        assert!(sidecar.exists());
        let Some(loaded_resume) = load_remote_resume_state(dir.path(), TableId(99), 1)
            .unwrap_or_else(|e| panic!("load resume: {e}"))
        else {
            panic!("resume state present");
        };
        assert_eq!(loaded_resume.last_seen_swept_turns, 7);
        assert_eq!(loaded_resume.vault_notes, "Note from desk");
        assert!(format!("{loaded_resume:?}").contains("<redacted>"));
        assert!(
            load_remote_resume_state(dir.path(), TableId(99), 2)
                .unwrap_or_else(|e| panic!("absent resume: {e}"))
                .is_none()
        );

        let src = RemoteTranscriptSource {
            table_id: TableId(99),
            perspective_seat: 1,
            entries: vec![TranscriptRawEntry {
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: Some(1),
                channel: "whisper".to_owned(),
                header_summary: Some("SpotOffer Buy 2 Raw(0)".to_owned()),
                text: "Ping trader.synthetic@example.test or +1-555-019-4821".to_owned(),
            }],
        };
        let bundle = build_scrubbed_transcript_bundle(&src, Some((2, "Local @synth_desk note")));
        assert_eq!(bundle.schema_version, SCRUBBED_TRANSCRIPT_SCHEMA_VERSION);
        assert!(bundle.opt_in_confirmed);
        assert_eq!(bundle.entries.len(), 2);
        let tx_path = dir.path().join("game-99-seat-1.transcript.json");
        write_scrubbed_transcript_file(&tx_path, &bundle)
            .unwrap_or_else(|e| panic!("write transcript: {e}"));
        let reloaded = load_scrubbed_transcript_file(&tx_path)
            .unwrap_or_else(|e| panic!("load transcript: {e}"));
        assert_eq!(reloaded, bundle);

        let raw_path = dir.path().join("raw.bin");
        write_atomic_bytes(&raw_path, b"hello").unwrap_or_else(|e| panic!("write raw: {e}"));
        assert_eq!(
            read_raw_file_bytes(&raw_path).unwrap_or_else(|e| panic!("read raw: {e}")),
            b"hello"
        );
    }

    #[test]
    fn connect_loopback_and_sidecar_validation_errors() {
        for ok_url in [
            "http://127.0.0.1:8080/",
            "http://127.0.0.1",
            "http://[::1]:9000",
            "http://[::1]",
            "http://localhost:7000",
            "http://localhost",
        ] {
            let cli = GameTableLoopbackClient::connect_loopback(ok_url)
                .unwrap_or_else(|e| panic!("valid loopback {ok_url}: {e}"));
            assert!(cli.base_url().starts_with("http://"));
        }
        for bad_url in [
            "https://127.0.0.1:8080",
            "ws://127.0.0.1:8080",
            "http://example.com:8080",
            "http://192.168.1.10:8080",
        ] {
            assert!(
                GameTableLoopbackClient::connect_loopback(bad_url).is_err(),
                "expected loopback refusal for {bad_url}"
            );
        }

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        assert!(read_raw_file_bytes(&dir.path().join("missing.bin")).is_err());

        // load_scrubbed_transcript_file error branches
        assert!(load_scrubbed_transcript_file(&dir.path().join("missing.json")).is_err());
        let bad_json_tx = dir.path().join("bad_json.json");
        write_atomic_bytes(&bad_json_tx, b"{not json")
            .unwrap_or_else(|e| panic!("write bad_json: {e}"));
        assert!(load_scrubbed_transcript_file(&bad_json_tx).is_err());

        let mut bad_bundle = build_scrubbed_transcript_bundle(
            &RemoteTranscriptSource {
                table_id: TableId(5),
                perspective_seat: 0,
                entries: Vec::new(),
            },
            None,
        );
        bad_bundle.opt_in_confirmed = false;
        let unconfirmed_tx = dir.path().join("unconfirmed.json");
        write_scrubbed_transcript_file(&unconfirmed_tx, &bad_bundle)
            .unwrap_or_else(|e| panic!("write unconfirmed: {e}"));
        assert!(load_scrubbed_transcript_file(&unconfirmed_tx).is_err());

        bad_bundle.opt_in_confirmed = true;
        bad_bundle.schema_version = "wrong.schema.v0".to_owned();
        let bad_schema_tx = dir.path().join("bad_schema.json");
        write_scrubbed_transcript_file(&bad_schema_tx, &bad_bundle)
            .unwrap_or_else(|e| panic!("write bad_schema: {e}"));
        assert!(load_scrubbed_transcript_file(&bad_schema_tx).is_err());

        // load_remote_resume_state error branches
        let sidecar = remote_resume_sidecar_path(dir.path(), TableId(12), 1);
        write_atomic_bytes(&sidecar, b"{corrupt").unwrap_or_else(|e| panic!("write corrupt: {e}"));
        assert!(load_remote_resume_state(dir.path(), TableId(12), 1).is_err());

        let wrong_meta = RemoteClientResumeState {
            version: "wrong".to_owned(),
            table_id: 999,
            seat: 4,
            last_seen_swept_turns: 0,
            vault_notes: String::new(),
        };
        let wrong_bytes = serde_json::to_vec(&wrong_meta).unwrap_or_default();
        write_atomic_bytes(&sidecar, &wrong_bytes).unwrap_or_else(|e| panic!("write meta: {e}"));
        assert!(load_remote_resume_state(dir.path(), TableId(12), 1).is_err());

        let block_dir = dir.path().join("block_dir");
        if let Err(e) = fs::create_dir_all(block_dir.join("sub")) {
            panic!("mkdir: {e}");
        }
        assert!(write_atomic_bytes(&block_dir, b"x").is_err());
        let _ = fs::remove_file(&sidecar);
        if let Err(e) = fs::create_dir_all(&sidecar) {
            panic!("mkdir sidecar: {e}");
        }
        assert!(load_remote_resume_state(dir.path(), TableId(12), 1).is_err());
    }

    #[test]
    fn loopback_client_maps_http_error_and_success_responses() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("addr: {e}"));
        let handle = std::thread::spawn(move || {
            for _ in 0..7 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("");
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
                    use std::io::Read;
                    let mut buf = vec![0u8; cl];
                    let _ = reader.read_exact(&mut buf);
                }
                let (status, reason, body): (u16, &str, &[u8]) = match path {
                    "/v1/market-action" => {
                        (422, "Unprocessable Entity", br#"{"error":"bad order"}"#)
                    }
                    "/v1/submit-turn" => (500, "Internal Server Error", b"boom"),
                    "/v1/whisper/submit" => (422, "Unprocessable Entity", br#"{"error":"drop"}"#),
                    "/v1/whisper/tick" => (409, "Conflict", br#"{"error":"tick blocked"}"#),
                    "/v1/replay-bytes" => (200, "OK", b"{\"replay\":true}"),
                    "/v1/transcript-source/0" => (400, "Bad Request", br#"{"error":"bad seat"}"#),
                    _ => (200, "OK", b"{}"),
                };
                let hdr = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut ks = LocalKeyStore::open(dir.path()).unwrap_or_else(|e| panic!("keystore: {e}"));
        let cli = GameTableLoopbackClient::connect_loopback(&format!("http://{addr}"))
            .unwrap_or_else(|e| panic!("connect: {e}"));

        let act = MarketAction::CancelOffer {
            seat: 0,
            offer_id: 1,
        };
        assert!(matches!(
            cli.submit_market_action(&mut ks, TableId(1), 1, 0, 1, act),
            Err(RelayError::SeatConfig(_))
        ));
        assert!(matches!(
            cli.submit_turn_bundle(&mut ks, TableId(1), 1, 0, SealedOrderBundle::default()),
            Err(RelayError::Io(_))
        ));

        let env = crate::UnsignedWhisperEnvelope {
            table_id: TableId(1),
            turn: 1,
            sub_round: 1,
            sender_seat: 0,
            recipient_seat: 1,
            envelope_seq: 1,
            header: league_seat_types::IntentHeader::SpotOffer {
                side: league_seat_types::OfferSide::Buy,
                good: league_seat_types::AssetId::Raw(0),
                whole_units: 1,
                unit_price_cred: 1000,
                domain_id: None,
            },
            untrusted_body: "ok".to_owned(),
        };
        let signed = ks
            .sign_whisper(&env)
            .unwrap_or_else(|e| panic!("sign whisper: {e}"));
        assert!(cli.submit_whisper(&signed).is_err());
        assert!(cli.release_whisper_tick().is_err());
        assert_eq!(
            cli.fetch_replay_bytes()
                .unwrap_or_else(|e| panic!("replay bytes: {e}")),
            b"{\"replay\":true}"
        );
        assert!(cli.fetch_transcript_source(0).is_err());

        // Also cover encode helpers
        let info = RemoteTableInfo {
            table_id: TableId(1),
            mode: TableMode::Game,
            seat_count: 4,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat_identities: vec![SeatIdentity::Human; 4],
            initial_seat_identities: vec![SeatIdentity::Human; 4],
        };
        assert!(
            !encode_remote_table_info_json(&info)
                .unwrap_or_default()
                .is_empty()
        );

        let _ = cli.fetch_state(99);
        let _ = handle.join();
    }
}
