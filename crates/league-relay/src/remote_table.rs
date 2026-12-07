#![forbid(unsafe_code)]
//! Hardened Game Mode table client, Ed25519 HTTP read authentication, SSRF-safe URL validation,
//! resume sidecar, and opt-in PII-scrubbed transcript export.
//!
//! `league-tui --join` and `league-relay --join` share this transport module over loopback HTTP
//! (`127.0.0.1`, `[::1]`, or `localhost` with explicit opt-in) or remote HTTPS behind Caddy 2 with
//! strict DNS-rebinding protection. Raw secrets and personal details stay off transcripts: opt-in
//! transcript export runs [`scrub_personal_details`] deterministically before writing
//! `game-<id>-seat-<seat>.transcript.json` (`ml.transcript.scrubbed.v1`).

use std::fmt;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use league_error::scrub_secret_text;
use league_seat_types::{
    MarketAction, RemoteTableSnapshot, SealedOrderBundle, SeatIdentity, TableId, TableMode,
    TurnPacePreset, TurnPhase,
};
use serde::{Deserialize, Serialize};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::error::RelayError;
use crate::keystore::{LocalKeyStore, verify_ed25519_domain_signature};
use crate::whisper_relay::SignedWhisperEnvelope;

/// Domain separator prefixed to `/v1/join` Ed25519 signatures.
pub const REMOTE_JOIN_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-join\0";

/// Domain separator prefixed to `/v1/market-action` Ed25519 signatures.
pub const REMOTE_MARKET_ACTION_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-market-action\0";

/// Domain separator prefixed to `/v1/submit-turn` Ed25519 signatures.
pub const REMOTE_TURN_BUNDLE_DOMAIN_TAG: &[u8] = b"merchant-league/v2/remote-turn-bundle\0";

/// Domain separator prefixed to Ed25519 HTTP read-authentication preimages (`GET /v1/state/<seat>`,
/// `GET /v1/transcript-source/<seat>`).
pub const HTTP_READ_AUTH_DOMAIN_TAG: &[u8] = b"ml.http-read-auth.v1\0";

/// HTTP header carrying the canonical decimal table ID for Ed25519 read authentication.
pub const HEADER_GAME_TABLE: &str = "X-Game-Table";

/// HTTP header carrying the canonical decimal seat index for Ed25519 read authentication.
pub const HEADER_GAME_SEAT: &str = "X-Game-Seat";

/// HTTP header carrying the signed `i64` Unix timestamp (seconds) for Ed25519 read authentication.
pub const HEADER_GAME_TIMESTAMP: &str = "X-Game-Timestamp";

/// HTTP header carrying the 32 lowercase hex chars (16 CSPRNG bytes) nonce for read authentication.
pub const HEADER_GAME_NONCE: &str = "X-Game-Nonce";

/// HTTP header carrying the 128 lowercase hex chars (64-byte Ed25519 signature) for read auth.
pub const HEADER_GAME_SIGNATURE: &str = "X-Game-Signature";

/// Maximum allowed absolute clock skew (seconds) between client and server (`120s` total window).
pub const HTTP_READ_AUTH_MAX_SKEW_SECS: u64 = 60;

/// Maximum live nonces retained per `(table_id, seat)` before returning `429 Too Many Requests`.
pub const HTTP_READ_AUTH_MAX_NONCES_PER_SEAT: usize = 512;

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
    if bytes.len() >= 9
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && bytes[3..8].eq_ignore_ascii_case(b"users")
        && matches!(bytes[8], b'\\' | b'/')
    {
        return Some(9);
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
    LocalKeyStore::resolve_dir(save_dir)
        .join(format!("table-{}-seat-{seat}.resume.json", table_id.0))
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
    static WRITE_ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);
    let mut opened: Option<(PathBuf, fs::File)> = None;
    for _ in 0..64 {
        let seq = WRITE_ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".tmp-{file_name}-{}-{seq}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                opened = Some((candidate, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(RelayError::Io(format!(
                    "failed creating {}: {e}",
                    candidate.display()
                )));
            }
        }
    }
    let Some((tmp_path, mut f)) = opened else {
        return Err(RelayError::Io(
            "failed to allocate unique temporary file".to_owned(),
        ));
    };
    let write_res = (|| -> std::io::Result<()> {
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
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
    })?;
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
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

/// Canonical Ed25519 read-authentication HTTP header values attached to
/// `GET /v1/state/<seat>` and `GET /v1/transcript-source/<seat>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedReadAuthHeaders {
    /// `X-Game-Table`: canonical decimal table ID.
    pub table: String,
    /// `X-Game-Seat`: canonical decimal seat index.
    pub seat: String,
    /// `X-Game-Timestamp`: signed `i64` Unix seconds.
    pub timestamp: String,
    /// `X-Game-Nonce`: 32 lowercase ASCII hex chars (`16` CSPRNG bytes).
    pub nonce: String,
    /// `X-Game-Signature`: 128 lowercase ASCII hex chars (`64`-byte Ed25519 signature).
    pub signature: String,
}

fn push_len_prefixed_u16(out: &mut Vec<u8>, label: &str, value: &str) -> Result<(), RelayError> {
    let len = u16::try_from(value.len()).map_err(|_| {
        RelayError::Usage(format!(
            "HTTP read-auth field '{label}' exceeds u16::MAX bytes"
        ))
    })?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

/// Builds the unambiguous length-prefixed binary payload signed after
/// [`HTTP_READ_AUTH_DOMAIN_TAG`]:
/// `u16_be(table_id.len()) || table_id || u16_be(seat.len()) || seat || u16_be(method.len()) ||
/// method || u16_be(raw_path_and_query.len()) || raw_path_and_query || i64_be(unix_ts) ||
/// nonce_16_bytes`.
pub fn http_read_auth_payload(
    table_id: &str,
    seat: &str,
    method: &str,
    raw_path_and_query: &str,
    unix_ts: i64,
    nonce: &[u8; 16],
) -> Result<Vec<u8>, RelayError> {
    let mut out = Vec::with_capacity(
        8 + table_id.len() + seat.len() + method.len() + raw_path_and_query.len() + 8 + 16,
    );
    push_len_prefixed_u16(&mut out, "table_id", table_id)?;
    push_len_prefixed_u16(&mut out, "seat", seat)?;
    push_len_prefixed_u16(&mut out, "method", method)?;
    push_len_prefixed_u16(&mut out, "raw_path_and_query", raw_path_and_query)?;
    out.extend_from_slice(&unix_ts.to_be_bytes());
    out.extend_from_slice(nonce);
    Ok(out)
}

/// Builds the full domain-tagged Ed25519 read-authentication binary preimage:
/// `b"ml.http-read-auth.v1\0" || http_read_auth_payload(...)`.
pub fn http_read_auth_preimage(
    table_id: &str,
    seat: &str,
    method: &str,
    raw_path_and_query: &str,
    unix_ts: i64,
    nonce: &[u8; 16],
) -> Result<Vec<u8>, RelayError> {
    let payload =
        http_read_auth_payload(table_id, seat, method, raw_path_and_query, unix_ts, nonce)?;
    let mut out = Vec::with_capacity(HTTP_READ_AUTH_DOMAIN_TAG.len() + payload.len());
    out.extend_from_slice(HTTP_READ_AUTH_DOMAIN_TAG);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Generates a fresh 16-byte OS-CSPRNG nonce for Ed25519 HTTP read authentication.
pub fn generate_read_auth_nonce() -> Result<[u8; 16], RelayError> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce)
        .map_err(|e| RelayError::Io(format!("OS CSPRNG failed generating read-auth nonce: {e}")))?;
    Ok(nonce)
}

/// Returns current wall-clock Unix timestamp in whole seconds (`i64`).
pub fn current_unix_timestamp_secs() -> Result<i64, RelayError> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| RelayError::Io(format!("system clock precedes UNIX_EPOCH: {e}")))?;
    i64::try_from(dur.as_secs())
        .map_err(|_| RelayError::Io("system clock Unix timestamp overflows i64".to_owned()))
}

fn is_lower_hex_str(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Parses a strictly lowercase 32-char hex nonce into `[u8; 16]`.
pub fn parse_read_auth_nonce_hex(nonce_hex: &str) -> Result<[u8; 16], RelayError> {
    if nonce_hex.len() != 32 || !is_lower_hex_str(nonce_hex) {
        return Err(RelayError::SeatConfig(
            "X-Game-Nonce must be 32 lowercase ASCII hex characters".to_owned(),
        ));
    }
    let decoded = hex::decode(nonce_hex)
        .map_err(|_| RelayError::SeatConfig("invalid X-Game-Nonce hex".to_owned()))?;
    decoded
        .try_into()
        .map_err(|_| RelayError::SeatConfig("X-Game-Nonce must decode to 16 bytes".to_owned()))
}

/// Signs an HTTP `GET` read-authentication request using `(table_id, seat)`'s `.league/` Ed25519
/// session key.
pub fn sign_http_read_auth(
    keystore: &mut LocalKeyStore,
    table_id: TableId,
    seat: u8,
    raw_path_and_query: &str,
    unix_ts: i64,
    nonce: [u8; 16],
) -> Result<SignedReadAuthHeaders, RelayError> {
    let table_str = table_id.0.to_string();
    let seat_str = seat.to_string();
    let payload = http_read_auth_payload(
        &table_str,
        &seat_str,
        "GET",
        raw_path_and_query,
        unix_ts,
        &nonce,
    )?;
    let signature =
        keystore.sign_domain_bytes(table_id, seat, HTTP_READ_AUTH_DOMAIN_TAG, &payload)?;
    Ok(SignedReadAuthHeaders {
        table: table_str,
        seat: seat_str,
        timestamp: unix_ts.to_string(),
        nonce: hex::encode(nonce),
        signature,
    })
}

/// Strictly verifies Ed25519 read-authentication headers against `pubkey_hex` using
/// `VerifyingKey::verify_strict`, returning the decoded 16-byte nonce on success.
#[allow(clippy::too_many_arguments)]
pub fn verify_http_read_auth_signature(
    pubkey_hex: &str,
    table_id: &str,
    seat: &str,
    method: &str,
    raw_path_and_query: &str,
    unix_ts: i64,
    nonce_hex: &str,
    signature_hex: &str,
) -> Result<[u8; 16], RelayError> {
    let nonce = parse_read_auth_nonce_hex(nonce_hex)?;
    if signature_hex.len() != 128 || !is_lower_hex_str(signature_hex) {
        return Err(RelayError::SeatConfig(
            "X-Game-Signature must be 128 lowercase ASCII hex characters".to_owned(),
        ));
    }
    let payload =
        http_read_auth_payload(table_id, seat, method, raw_path_and_query, unix_ts, &nonce)?;
    verify_ed25519_domain_signature(
        pubkey_hex,
        HTTP_READ_AUTH_DOMAIN_TAG,
        &payload,
        signature_hex,
    )?;
    Ok(nonce)
}

/// Returns `true` when `ip` (after canonical IPv4-mapped IPv6 collapsing via
/// [`IpAddr::to_canonical`]) belongs to any forbidden remote destination range:
/// loopback (`127.0.0.0/8`, `::1`), RFC 1918 private (`10/8`, `172.16/12`, `192.168/16`),
/// link-local / cloud IMDS (`169.254/16`, `fe80::/10`), ULA (`fc00::/7`), CGNAT (`100.64/10`),
/// multicast, broadcast / reserved (`240/4`), or unspecified (`0.0.0.0/8`, `::`).
#[must_use]
pub fn is_forbidden_remote_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_unspecified()
                || a == 0
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
                || v4.is_multicast()
                || v4.is_broadcast()
                || a >= 240
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_site_local = (segs[0] & 0xffc0) == 0xfec0;
            let is_nat64_well_known = segs[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0];
            let is_ipv4_compat = segs[0..6] == [0, 0, 0, 0, 0, 0];
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || is_ula
                || is_link_local
                || is_site_local
                || is_nat64_well_known
                || is_ipv4_compat
        }
    }
}

fn is_strict_loopback_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST,
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinNetworkMode {
    LoopbackHttp,
    RemoteHttps,
}

#[derive(Debug, Clone, Copy)]
struct SsrfGuardedResolver {
    mode: JoinNetworkMode,
}

fn validate_resolved_socket_addrs(
    mut out: ResolvedSocketAddrs,
    resolved: &[SocketAddr],
    mode: JoinNetworkMode,
) -> Result<ResolvedSocketAddrs, ureq::Error> {
    if resolved.is_empty() {
        return Err(ureq::Error::HostNotFound);
    }
    for sa in resolved {
        let canonical = sa.ip().to_canonical();
        match mode {
            JoinNetworkMode::RemoteHttps => {
                if is_forbidden_remote_ip(canonical) {
                    return Err(ureq::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "SSRF_DNS_REBIND_BLOCKED: remote HTTPS host resolved to forbidden address {canonical}"
                        ),
                    )));
                }
            }
            JoinNetworkMode::LoopbackHttp => {
                if !is_strict_loopback_ip(canonical) {
                    return Err(ureq::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "LOOPBACK_DNS_BLOCKED: loopback host resolved to non-loopback address {canonical}"
                        ),
                    )));
                }
            }
        }
        out.push(SocketAddr::new(canonical, sa.port()));
    }
    Ok(out)
}

impl Resolver for SsrfGuardedResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let resolved = DefaultResolver::default().resolve(uri, config, timeout)?;
        validate_resolved_socket_addrs(self.empty(), &resolved, self.mode)
    }
}

fn parse_and_validate_join_url(
    raw_url: &str,
    allow_loopback_http: bool,
) -> Result<(String, JoinNetworkMode), RelayError> {
    let trimmed = raw_url.trim();
    let parsed = url::Url::parse(trimmed).map_err(|e| {
        RelayError::Usage(format!(
            "JOIN_URL_INVALID: invalid --join URL '{trimmed}': {e}"
        ))
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RelayError::Usage(
            "JOIN_URL_USERINFO_FORBIDDEN: --join URL must not contain userinfo or password"
                .to_owned(),
        ));
    }
    if parsed.query().is_some() {
        return Err(RelayError::Usage(
            "JOIN_URL_QUERY_FORBIDDEN: --join URL must not contain a query string".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(RelayError::Usage(
            "JOIN_URL_FRAGMENT_FORBIDDEN: --join URL must not contain a fragment".to_owned(),
        ));
    }
    if matches!(parsed.port_or_known_default(), None | Some(0)) {
        return Err(RelayError::Usage(
            "JOIN_URL_INVALID_PORT: --join URL must specify a non-zero port".to_owned(),
        ));
    }
    if parsed.path() != "/" {
        return Err(RelayError::Usage(format!(
            "JOIN_URL_PATH_FORBIDDEN: --join URL must be an origin URL without a path suffix, got '{}'",
            parsed.path()
        )));
    }
    let Some(host) = parsed.host() else {
        return Err(RelayError::Usage(
            "JOIN_URL_MISSING_HOST: --join URL must specify a host".to_owned(),
        ));
    };

    let mode = match parsed.scheme() {
        "http" => match host {
            url::Host::Ipv4(v4) if v4 == Ipv4Addr::LOCALHOST => JoinNetworkMode::LoopbackHttp,
            url::Host::Ipv6(v6) if v6 == Ipv6Addr::LOCALHOST => JoinNetworkMode::LoopbackHttp,
            url::Host::Domain(dom)
                if allow_loopback_http && dom.eq_ignore_ascii_case("localhost") =>
            {
                JoinNetworkMode::LoopbackHttp
            }
            url::Host::Domain(dom) if dom.eq_ignore_ascii_case("localhost") => {
                return Err(RelayError::Usage(
                    "JOIN_URL_LOCALHOST_OPT_IN: http://localhost requires explicit --allow-loopback-http flag (or use literal 127.0.0.1 / [::1])".to_owned(),
                ));
            }
            _ => {
                return Err(RelayError::Usage(format!(
                    "JOIN_URL_NOT_LOOPBACK: http:// is allowed exclusively for literal 127.0.0.1 or [::1]; remote hosts require https:// (got '{trimmed}')"
                )));
            }
        },
        "https" => match host {
            url::Host::Ipv4(v4) => {
                let canonical = IpAddr::V4(v4).to_canonical();
                if is_forbidden_remote_ip(canonical) {
                    return Err(RelayError::Usage(format!(
                        "JOIN_URL_SSRF_BLOCKED: remote https:// target IP {canonical} is in a forbidden private/loopback/link-local range"
                    )));
                }
                JoinNetworkMode::RemoteHttps
            }
            url::Host::Ipv6(v6) => {
                let canonical = IpAddr::V6(v6).to_canonical();
                if is_forbidden_remote_ip(canonical) {
                    return Err(RelayError::Usage(format!(
                        "JOIN_URL_SSRF_BLOCKED: remote https:// target IP {canonical} is in a forbidden private/loopback/link-local range"
                    )));
                }
                JoinNetworkMode::RemoteHttps
            }
            url::Host::Domain(dom) => {
                let clean = dom.trim_end_matches('.').to_ascii_lowercase();
                if clean.is_empty() || clean == "localhost" || clean.ends_with(".localhost") {
                    return Err(RelayError::Usage(format!(
                        "JOIN_URL_SSRF_BLOCKED: remote https:// host '{dom}' targets loopback"
                    )));
                }
                JoinNetworkMode::RemoteHttps
            }
        },
        scheme => {
            return Err(RelayError::Usage(format!(
                "JOIN_URL_BAD_SCHEME: --join URL scheme must be http or https, got '{scheme}'"
            )));
        }
    };

    let host_str = parsed
        .host_str()
        .ok_or_else(|| RelayError::Usage("JOIN_URL_MISSING_HOST: missing host".to_owned()))?;
    let base_url = match parsed.port() {
        Some(port) => format!("{}://{host_str}:{port}", parsed.scheme()),
        None => format!("{}://{host_str}", parsed.scheme()),
    };
    Ok((base_url, mode))
}

const DEFAULT_HTTP_TIMEOUT_CONNECT: Duration = Duration::from_secs(10);
const DEFAULT_HTTP_TIMEOUT_GLOBAL: Duration = Duration::from_secs(180);
const POLL_HTTP_TIMEOUT_CONNECT: Duration = Duration::from_secs(5);
const POLL_HTTP_TIMEOUT_GLOBAL: Duration = Duration::from_secs(5);

fn build_guarded_agent_with_timeouts(
    mode: JoinNetworkMode,
    timeout_connect: Duration,
    timeout_global: Duration,
) -> ureq::Agent {
    let builder = Config::builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .timeout_connect(Some(timeout_connect))
        .timeout_global(Some(timeout_global));
    let config = match mode {
        JoinNetworkMode::RemoteHttps => builder.https_only(true).build(),
        JoinNetworkMode::LoopbackHttp => builder.build(),
    };
    ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        SsrfGuardedResolver { mode },
    )
}

fn build_guarded_agent(mode: JoinNetworkMode) -> ureq::Agent {
    build_guarded_agent_with_timeouts(
        mode,
        DEFAULT_HTTP_TIMEOUT_CONNECT,
        DEFAULT_HTTP_TIMEOUT_GLOBAL,
    )
}

fn build_guarded_poll_agent(mode: JoinNetworkMode) -> ureq::Agent {
    build_guarded_agent_with_timeouts(mode, POLL_HTTP_TIMEOUT_CONNECT, POLL_HTTP_TIMEOUT_GLOBAL)
}

pub(crate) fn parse_and_validate_loopback_http_url(
    raw_url: &str,
    allow_localhost: bool,
) -> Result<String, RelayError> {
    let (base_url, mode) = parse_and_validate_join_url(raw_url, allow_localhost)?;
    if mode != JoinNetworkMode::LoopbackHttp {
        return Err(RelayError::Usage(format!(
            "LOOPBACK_URL_REQUIRED: expected loopback http:// URL, got '{base_url}'"
        )));
    }
    Ok(base_url)
}

pub(crate) fn build_loopback_http_agent() -> ureq::Agent {
    build_guarded_agent(JoinNetworkMode::LoopbackHttp)
}

pub(crate) fn build_loopback_poll_http_agent() -> ureq::Agent {
    build_guarded_poll_agent(JoinNetworkMode::LoopbackHttp)
}

/// Hardened HTTP/HTTPS client connecting `league-tui --join` and `league-relay --join` to a
/// [`GameTableSteward`](https://docs.rs/) table server with SSRF/DNS-rebinding protection and
/// canonical Ed25519 read authentication.
#[derive(Clone)]
pub struct GameTableLoopbackClient {
    base_url: String,
    mode: JoinNetworkMode,
    agent: ureq::Agent,
    poll_agent: ureq::Agent,
}

impl fmt::Debug for GameTableLoopbackClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GameTableLoopbackClient")
            .field("base_url", &self.base_url)
            .field("mode", &self.mode)
            .finish()
    }
}

impl PartialEq for GameTableLoopbackClient {
    fn eq(&self, other: &Self) -> bool {
        self.base_url == other.base_url && self.mode == other.mode
    }
}

impl Eq for GameTableLoopbackClient {}

impl GameTableLoopbackClient {
    /// Connects to a validated `--join <url>` (literal loopback `http://127.0.0.1` / `http://[::1]`
    /// or remote `https://` with connect-time SSRF / DNS-rebinding enforcement).
    pub fn connect(raw_url: &str) -> Result<Self, RelayError> {
        Self::connect_with_options(raw_url, false)
    }

    /// Connects to a validated `--join <url>`, optionally permitting `http://localhost` when
    /// `allow_loopback_http` is `true` (still enforcing loopback-only DNS resolution).
    pub fn connect_with_options(
        raw_url: &str,
        allow_loopback_http: bool,
    ) -> Result<Self, RelayError> {
        let (base_url, mode) = parse_and_validate_join_url(raw_url, allow_loopback_http)?;
        let agent = build_guarded_agent(mode);
        let poll_agent = build_guarded_poll_agent(mode);
        Ok(Self {
            base_url,
            mode,
            agent,
            poll_agent,
        })
    }

    /// Connects strictly to a literal loopback `http://127.0.0.1` or `http://[::1]` table server,
    /// refusing remote URLs and `localhost` unless [`Self::connect_with_options`] is used.
    pub fn connect_loopback(raw_url: &str) -> Result<Self, RelayError> {
        let (base_url, mode) = parse_and_validate_join_url(raw_url, false)?;
        if mode != JoinNetworkMode::LoopbackHttp {
            return Err(RelayError::Usage(format!(
                "JOIN_URL_NOT_LOOPBACK: connect_loopback accepts literal loopback http:// URLs only, got '{base_url}'"
            )));
        }
        let agent = build_guarded_agent(mode);
        let poll_agent = build_guarded_poll_agent(mode);
        Ok(Self {
            base_url,
            mode,
            agent,
            poll_agent,
        })
    }

    /// Returns the validated canonical base URL (`http://127.0.0.1:<port>` or `https://<host>`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns `true` when this client targets a remote `https://` host with SSRF guard active.
    #[must_use]
    pub const fn is_remote_https(&self) -> bool {
        matches!(self.mode, JoinNetworkMode::RemoteHttps)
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
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("table /v1/table-info failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("table /v1/table-info read failed: {e}")))?;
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
        let mut resp = self
            .agent
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("table /v1/join failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("table /v1/join read failed: {e}")))?;
        let snap = Self::parse_json_text(status, &text, "/v1/join")?;
        Ok((pubkey_hex, snap))
    }

    fn authenticated_get_text(
        &self,
        agent: &ureq::Agent,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        seat: u8,
        endpoint: &str,
    ) -> Result<(u16, String), RelayError> {
        let unix_ts = current_unix_timestamp_secs()?;
        let nonce = generate_read_auth_nonce()?;
        let headers = sign_http_read_auth(keystore, table_id, seat, endpoint, unix_ts, nonce)?;
        let url = format!("{}{endpoint}", self.base_url);
        let mut resp = agent
            .get(&url)
            .header(HEADER_GAME_TABLE, &headers.table)
            .header(HEADER_GAME_SEAT, &headers.seat)
            .header(HEADER_GAME_TIMESTAMP, &headers.timestamp)
            .header(HEADER_GAME_NONCE, &headers.nonce)
            .header(HEADER_GAME_SIGNATURE, &headers.signature)
            .call()
            .map_err(|e| RelayError::Io(format!("table {endpoint} failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("table {endpoint} read failed: {e}")))?;
        Ok((status, text))
    }

    /// Fetches the Ed25519-authenticated [`RemoteTableSnapshot`] for `seat` from
    /// `GET /v1/state/<seat>` using the short bounded poll agent.
    pub fn fetch_state(
        &self,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        seat: u8,
    ) -> Result<RemoteTableSnapshot, RelayError> {
        let endpoint = format!("/v1/state/{seat}");
        let (status, text) =
            self.authenticated_get_text(&self.poll_agent, keystore, table_id, seat, &endpoint)?;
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
        let mut resp = self
            .agent
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("table /v1/market-action failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("table /v1/market-action read failed: {e}")))?;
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
        let mut resp = self
            .agent
            .post(&url)
            .send_json(&req)
            .map_err(|e| RelayError::Io(format!("table /v1/submit-turn failed: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| RelayError::Io(format!("table /v1/submit-turn read failed: {e}")))?;
        Self::parse_json_text(status, &text, "/v1/submit-turn")
    }

    /// Submits one signed whisper envelope to `POST /v1/whisper/submit`.
    pub fn submit_whisper(&self, envelope: &SignedWhisperEnvelope) -> Result<(), RelayError> {
        let url = format!("{}/v1/whisper/submit", self.base_url);
        let mut resp = self
            .agent
            .post(&url)
            .send_json(envelope)
            .map_err(|e| RelayError::Io(format!("table /v1/whisper/submit failed: {e}")))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        if status == 200 {
            return Ok(());
        }
        Err(map_http_error(status, "/v1/whisper/submit", &body))
    }

    /// Fetches canonical completed season replay JSON bytes via `GET /v1/replay-bytes`.
    pub fn fetch_replay_bytes(&self) -> Result<Vec<u8>, RelayError> {
        let url = format!("{}/v1/replay-bytes", self.base_url);
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| RelayError::Io(format!("table /v1/replay-bytes failed: {e}")))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| RelayError::Io(format!("table /v1/replay-bytes read failed: {e}")))?;
        if status != 200 {
            let text = String::from_utf8_lossy(&bytes);
            return Err(map_http_error(status, "/v1/replay-bytes", &text));
        }
        Ok(bytes)
    }

    /// Fetches Ed25519-authenticated raw whisper entries visible to `seat` for opt-in scrubbed
    /// transcript export via `GET /v1/transcript-source/<seat>`.
    pub fn fetch_transcript_source(
        &self,
        keystore: &mut LocalKeyStore,
        table_id: TableId,
        seat: u8,
    ) -> Result<RemoteTranscriptSource, RelayError> {
        let endpoint = format!("/v1/transcript-source/{seat}");
        let (status, text) =
            self.authenticated_get_text(&self.agent, keystore, table_id, seat, &endpoint)?;
        Self::parse_json_text(status, &text, &endpoint)
    }
}

fn map_http_error(status: u16, endpoint: &str, body: &str) -> RelayError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned());
    let detail = if status == 401
        && let Some(server_ts) = parsed
            .as_ref()
            .and_then(|v| v.get("server_unix_ts").and_then(|t| t.as_i64()))
    {
        scrub_secret_text(&format!(
            "CLOCK_SKEW: table {endpoint} (401): {msg} (server_unix_ts={server_ts}; sync local clock with NTP)"
        ))
    } else {
        scrub_secret_text(&format!("table {endpoint} ({status}): {msg}"))
    };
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
        let cgnat_url = format!("https://{}", Ipv4Addr::new(100, 64, 0, 1));
        for bad in [
            "https://127.0.0.1:8080",
            "https://[::1]:8080",
            "https://[::ffff:127.0.0.1]:8080",
            "https://[::ffff:169.254.169.254]:8080",
            "https://169.254.169.254",
            "https://10.0.0.1",
            "https://172.16.0.1",
            "https://192.168.1.1",
            cgnat_url.as_str(),
            "https://[fc00::1]",
            "https://[fe80::1]",
            "https://localhost:8443",
            "https://sub.localhost:8443",
            "http://192.168.1.10:8080",
            "http://example.test:8080",
            "http://localhost:7070",
            "http://[::ffff:127.0.0.1]:8080",
            "http://127.0.0.1:0",
            "https://table.example.test:0",
            "https://user:pass@table.example.test",
            "https://user@table.example.test",
            "https://table.example.test?foo=bar",
            "https://table.example.test#frag",
            "https://table.example.test/subpath",
            "ws://127.0.0.1:8080",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            let Err(err) = GameTableLoopbackClient::connect(bad) else {
                panic!("invalid or unsafe URL must be refused: {bad}");
            };
            assert_eq!(err.code(), "INVALID_USAGE", "bad URL `{bad}`: {err}");
        }
        for ok_loopback in [
            "http://127.0.0.1:7070/",
            "http://127.0.0.1",
            "http://[::1]:7070",
            "http://[::1]",
        ] {
            let cli = GameTableLoopbackClient::connect_loopback(ok_loopback)
                .unwrap_or_else(|e| panic!("loopback {ok_loopback}: {e}"));
            assert!(!cli.is_remote_https());
        }
        // localhost requires explicit allow_loopback_http opt-in
        assert!(GameTableLoopbackClient::connect_loopback("http://localhost:7070").is_err());
        let local_opt =
            GameTableLoopbackClient::connect_with_options("http://localhost:7070", true)
                .unwrap_or_else(|e| panic!("localhost opt-in: {e}"));
        assert_eq!(local_opt.base_url(), "http://localhost:7070");
        assert!(!local_opt.is_remote_https());

        // Remote HTTPS host allowed with connect(), refused by connect_loopback()
        let remote = GameTableLoopbackClient::connect("https://table.example.test:8443/")
            .unwrap_or_else(|e| panic!("remote https: {e}"));
        assert_eq!(remote.base_url(), "https://table.example.test:8443");
        assert!(remote.is_remote_https());
        assert!(GameTableLoopbackClient::connect_loopback("https://table.example.test").is_err());
        let remote_ip = GameTableLoopbackClient::connect("https://203.0.113.10:443")
            .unwrap_or_else(|e| panic!("public ipv4 https: {e}"));
        assert!(remote_ip.is_remote_https());
        let remote_v6 = GameTableLoopbackClient::connect("https://[2001:db8::1]:8443")
            .unwrap_or_else(|e| panic!("public ipv6 https: {e}"));
        assert!(remote_v6.is_remote_https());
        assert_eq!(remote, remote.clone());
        assert!(format!("{remote:?}").contains("RemoteHttps"));
    }

    #[test]
    fn ssrf_resolver_blocks_dns_rebinding_and_ipv4_mapped_ipv6_at_connect_time() {
        let resolver_remote = SsrfGuardedResolver {
            mode: JoinNetworkMode::RemoteHttps,
        };
        let resolver_loopback = SsrfGuardedResolver {
            mode: JoinNetworkMode::LoopbackHttp,
        };

        // Empty resolution fails closed with HostNotFound.
        assert!(
            validate_resolved_socket_addrs(
                resolver_remote.empty(),
                &[],
                JoinNetworkMode::RemoteHttps
            )
            .is_err()
        );

        let mut forbidden_ips: Vec<IpAddr> = [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "127.0.0.2",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "ff02::1",
            "fec0::1",
            "64:ff9b::169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:192.168.0.1",
        ]
        .iter()
        .map(|s| {
            s.parse::<IpAddr>()
                .unwrap_or_else(|e| panic!("parse ip {s}: {e}"))
        })
        .collect();
        let cgnat_low = Ipv4Addr::new(100, 64, 0, 1);
        let cgnat_high = Ipv4Addr::new(100, 127, 255, 254);
        forbidden_ips.push(IpAddr::V4(cgnat_low));
        forbidden_ips.push(IpAddr::V4(cgnat_high));
        forbidden_ips.push(IpAddr::V6(cgnat_low.to_ipv6_mapped()));

        for ip in forbidden_ips {
            assert!(
                is_forbidden_remote_ip(ip),
                "expected forbidden remote IP for {ip}"
            );
            let sa = SocketAddr::new(ip, 443);
            let err = validate_resolved_socket_addrs(
                resolver_remote.empty(),
                &[sa],
                JoinNetworkMode::RemoteHttps,
            )
            .err()
            .unwrap_or_else(|| panic!("resolver must reject {ip}"));
            assert!(err.to_string().contains("SSRF_DNS_REBIND_BLOCKED"));
        }

        // Dual-record DNS rebinding (one public + one private) must still fail closed.
        let mixed = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 443),
        ];
        assert!(
            validate_resolved_socket_addrs(
                resolver_remote.empty(),
                &mixed,
                JoinNetworkMode::RemoteHttps
            )
            .is_err()
        );

        // Public IPv4, public IPv6, and IPv4-mapped public IPv6 pass remote HTTPS resolver.
        let ok_remote = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 443),
            SocketAddr::new(
                "2001:db8::5"
                    .parse::<IpAddr>()
                    .unwrap_or_else(|e| panic!("v6: {e}")),
                443,
            ),
            SocketAddr::new(
                "::ffff:203.0.113.11"
                    .parse::<IpAddr>()
                    .unwrap_or_else(|e| panic!("mapped v6: {e}")),
                443,
            ),
        ];
        let accepted = validate_resolved_socket_addrs(
            resolver_remote.empty(),
            &ok_remote,
            JoinNetworkMode::RemoteHttps,
        )
        .unwrap_or_else(|e| panic!("public remote addrs: {e}"));
        assert_eq!(accepted.len(), 3);
        assert_eq!(accepted[2].ip(), IpAddr::V4(Ipv4Addr::new(203, 0, 113, 11)));

        // Loopback resolver accepts 127.0.0.1 and ::1, rejects non-loopback (e.g. poisoned localhost).
        let ok_loop = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080),
        ];
        assert_eq!(
            validate_resolved_socket_addrs(
                resolver_loopback.empty(),
                &ok_loop,
                JoinNetworkMode::LoopbackHttp
            )
            .unwrap_or_else(|e| panic!("loopback addrs: {e}"))
            .len(),
            2
        );
        let bad_loop = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            8080,
        )];
        assert!(
            validate_resolved_socket_addrs(
                resolver_loopback.empty(),
                &bad_loop,
                JoinNetworkMode::LoopbackHttp
            )
            .is_err()
        );
    }

    #[test]
    fn http_read_auth_binary_preimage_and_strict_verify_round_trip() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut ks = LocalKeyStore::open(dir.path()).unwrap_or_else(|e| panic!("open: {e}"));
        let pubkey = ks
            .ensure_seat_key(TableId(9701), 2)
            .unwrap_or_else(|e| panic!("ensure key: {e}"));
        let nonce = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60,
            0x70, 0x80,
        ];
        let ts: i64 = 1_796_000_123;
        let path = "/v1/state/2";

        let preimage = http_read_auth_preimage("9701", "2", "GET", path, ts, &nonce)
            .unwrap_or_else(|e| panic!("preimage: {e}"));
        let mut expected = Vec::new();
        expected.extend_from_slice(b"ml.http-read-auth.v1\0");
        expected.extend_from_slice(&4_u16.to_be_bytes());
        expected.extend_from_slice(b"9701");
        expected.extend_from_slice(&1_u16.to_be_bytes());
        expected.extend_from_slice(b"2");
        expected.extend_from_slice(&3_u16.to_be_bytes());
        expected.extend_from_slice(b"GET");
        expected.extend_from_slice(&(path.len() as u16).to_be_bytes());
        expected.extend_from_slice(path.as_bytes());
        expected.extend_from_slice(&ts.to_be_bytes());
        expected.extend_from_slice(&nonce);
        assert_eq!(preimage, expected);

        let hdrs = sign_http_read_auth(&mut ks, TableId(9701), 2, path, ts, nonce)
            .unwrap_or_else(|e| panic!("sign: {e}"));
        assert_eq!(hdrs.table, "9701");
        assert_eq!(hdrs.seat, "2");
        assert_eq!(hdrs.timestamp, ts.to_string());
        assert_eq!(hdrs.nonce, "0123456789abcdef1020304050607080");
        assert_eq!(hdrs.signature.len(), 128);
        assert!(is_lower_hex_str(&hdrs.signature));

        let verified_nonce = verify_http_read_auth_signature(
            &pubkey,
            &hdrs.table,
            &hdrs.seat,
            "GET",
            path,
            ts,
            &hdrs.nonce,
            &hdrs.signature,
        )
        .unwrap_or_else(|e| panic!("verify: {e}"));
        assert_eq!(verified_nonce, nonce);

        // Tampered path, tampered ts, uppercase nonce, uppercase signature all fail closed.
        assert!(
            verify_http_read_auth_signature(
                &pubkey,
                &hdrs.table,
                &hdrs.seat,
                "GET",
                "/v1/state/1",
                ts,
                &hdrs.nonce,
                &hdrs.signature,
            )
            .is_err()
        );
        assert!(
            verify_http_read_auth_signature(
                &pubkey,
                &hdrs.table,
                &hdrs.seat,
                "GET",
                path,
                ts + 1,
                &hdrs.nonce,
                &hdrs.signature,
            )
            .is_err()
        );
        assert!(
            verify_http_read_auth_signature(
                &pubkey,
                &hdrs.table,
                &hdrs.seat,
                "GET",
                path,
                ts,
                &hdrs.nonce.to_ascii_uppercase(),
                &hdrs.signature,
            )
            .is_err()
        );
        assert!(
            verify_http_read_auth_signature(
                &pubkey,
                &hdrs.table,
                &hdrs.seat,
                "GET",
                path,
                ts,
                &hdrs.nonce,
                &hdrs.signature.to_ascii_uppercase(),
            )
            .is_err()
        );
        let huge = "a".repeat(usize::from(u16::MAX) + 1);
        assert!(http_read_auth_payload("1", "0", "GET", &huge, ts, &nonce).is_err());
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
        ] {
            let cli = GameTableLoopbackClient::connect_loopback(ok_url)
                .unwrap_or_else(|e| panic!("valid loopback {ok_url}: {e}"));
            assert!(cli.base_url().starts_with("http://"));
        }
        for ok_opt in ["http://localhost:7000", "http://localhost"] {
            let cli = GameTableLoopbackClient::connect_with_options(ok_opt, true)
                .unwrap_or_else(|e| panic!("valid localhost opt-in {ok_opt}: {e}"));
            assert!(cli.base_url().starts_with("http://localhost"));
        }
        for bad_url in [
            "https://127.0.0.1:8080",
            "ws://127.0.0.1:8080",
            "http://example.com:8080",
            "http://192.168.1.10:8080",
            "http://localhost:7000",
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
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut ks = LocalKeyStore::open(dir.path()).unwrap_or_else(|e| panic!("keystore: {e}"));
        let pub0 = ks
            .ensure_seat_key(TableId(1), 0)
            .unwrap_or_else(|e| panic!("pub0: {e}"));
        let pub0_srv = pub0.clone();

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
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                let mut cl = 0usize;
                let mut hdrs: BTreeMap<String, String> = BTreeMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if key == "content-length" {
                            cl = val.parse().unwrap_or(0);
                        }
                        hdrs.insert(key, val);
                    }
                }
                if cl > 0 {
                    use std::io::Read;
                    let mut buf = vec![0u8; cl];
                    let _ = reader.read_exact(&mut buf);
                }
                let (status, reason, extra_hdr, body): (u16, &str, &str, &[u8]) =
                    match path.as_str() {
                        "/v1/market-action" => {
                            (422, "Unprocessable Entity", "", br#"{"error":"bad order"}"#)
                        }
                        "/v1/submit-turn" => (500, "Internal Server Error", "", b"boom"),
                        "/v1/whisper/submit" => {
                            (422, "Unprocessable Entity", "", br#"{"error":"drop"}"#)
                        }
                        "/v1/replay-bytes" => (200, "OK", "", b"{\"replay\":true}"),
                        "/v1/transcript-source/0" => {
                            let ts = hdrs
                                .get("x-game-timestamp")
                                .and_then(|s| s.parse::<i64>().ok())
                                .unwrap_or(0);
                            assert!(
                                verify_http_read_auth_signature(
                                    &pub0_srv,
                                    hdrs.get("x-game-table").map_or("", String::as_str),
                                    hdrs.get("x-game-seat").map_or("", String::as_str),
                                    "GET",
                                    "/v1/transcript-source/0",
                                    ts,
                                    hdrs.get("x-game-nonce").map_or("", String::as_str),
                                    hdrs.get("x-game-signature").map_or("", String::as_str),
                                )
                                .is_ok(),
                                "client must attach valid Ed25519 read-auth headers"
                            );
                            (
                                401,
                                "Unauthorized",
                                "",
                                br#"{"error":"clock skew exceeded","server_unix_ts":1796000000}"#,
                            )
                        }
                        "/v1/table-info" => (
                            302,
                            "Found",
                            "Location: http://169.254.169.254/latest/meta-data/\r\n",
                            b"",
                        ),
                        "/v1/state/0" => (
                            429,
                            "Too Many Requests",
                            "Retry-After: 2\r\n",
                            br#"{"error":"rate limit"}"#,
                        ),
                        _ => (200, "OK", "", b"{}"),
                    };
                let hdr = format!(
                    "HTTP/1.1 {status} {reason}\r\n{extra_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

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
        assert_eq!(
            cli.fetch_replay_bytes()
                .unwrap_or_else(|e| panic!("replay bytes: {e}")),
            b"{\"replay\":true}"
        );

        // Clock-skew 401 surfaces NTP diagnostic + server_unix_ts.
        let skew_err = cli
            .fetch_transcript_source(&mut ks, TableId(1), 0)
            .err()
            .unwrap_or_else(|| panic!("expected clock skew 401"));
        assert!(skew_err.to_string().contains("CLOCK_SKEW"));
        assert!(skew_err.to_string().contains("1796000000"));
        assert!(skew_err.to_string().contains("NTP"));

        // 302 redirect to cloud IMDS is never followed (max_redirects(0)).
        let redir_err = cli
            .fetch_table_info()
            .err()
            .unwrap_or_else(|| panic!("302 redirect must fail"));
        assert!(
            redir_err.to_string().contains("302") || redir_err.to_string().contains("redirect")
        );

        // 429 Too Many Requests maps to retryable Io error.
        assert!(matches!(
            cli.fetch_state(&mut ks, TableId(1), 0),
            Err(RelayError::Io(_))
        ));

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
        let _ = handle.join();
    }

    #[test]
    fn scrub_user_paths_handles_multibyte_utf8_across_byte_offset_8_without_panic() {
        for raw in [
            "C:\\useréx\\file",
            "C:\\ab🦀cd",
            "D:/useréx/notes.txt",
            "Note C:\\useréx\\file and C:\\ab🦀cd",
        ] {
            let (clean, _) = scrub_personal_details(raw);
            assert_eq!(clean, raw);
        }
        let valid_multibyte_user = ["C:", "Users", "useréx", "desk.txt"].join("\\");
        let (scrubbed, summary) = scrub_personal_details(&valid_multibyte_user);
        assert_eq!(scrubbed, "[REDACTED_PATH]");
        assert_eq!(summary.paths_redacted, 1);

        let src = RemoteTranscriptSource {
            table_id: TableId(42),
            perspective_seat: 0,
            entries: vec![TranscriptRawEntry {
                turn: 1,
                sub_round: 1,
                sender_seat: 1,
                recipient_seat: Some(0),
                channel: "whisper".to_owned(),
                header_summary: None,
                text: "Check C:\\ab🦀cd and C:\\useréx\\file".to_owned(),
            }],
        };
        let bundle = build_scrubbed_transcript_bundle(&src, Some((1, "C:\\useréx\\memo")));
        assert_eq!(bundle.entries.len(), 2);
    }

    #[test]
    fn remote_resume_sidecar_path_is_pure_and_normalizes_dot_league() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let absent_root = tmp.path().join("absent_save_dir");
        let sidecar = remote_resume_sidecar_path(&absent_root, TableId(17), 2);
        assert_eq!(
            sidecar,
            absent_root
                .join(".league")
                .join("table-17-seat-2.resume.json")
        );
        assert!(!absent_root.exists());
        assert!(
            load_remote_resume_state(&absent_root, TableId(17), 2)
                .unwrap_or_else(|e| panic!("load absent: {e}"))
                .is_none()
        );
        assert!(!absent_root.exists());

        let direct_dot_league = tmp.path().join("custom").join(".league");
        let sidecar_direct = remote_resume_sidecar_path(&direct_dot_league, TableId(17), 2);
        assert_eq!(
            sidecar_direct,
            direct_dot_league.join("table-17-seat-2.resume.json")
        );
    }

    #[test]
    fn fetch_state_uses_short_poll_timeout_on_stalled_server() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::time::Instant;

        assert!(POLL_HTTP_TIMEOUT_CONNECT <= Duration::from_secs(5));
        assert!(POLL_HTTP_TIMEOUT_GLOBAL <= Duration::from_secs(5));
        assert_eq!(DEFAULT_HTTP_TIMEOUT_GLOBAL, Duration::from_secs(180));

        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut ks = LocalKeyStore::open(tmp.path()).unwrap_or_else(|e| panic!("keystore: {e}"));
        let _ = ks
            .ensure_seat_key(TableId(9), 0)
            .unwrap_or_else(|e| panic!("ensure key: {e}"));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("addr: {e}"));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let th = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                while !stop_bg.load(AtomicOrdering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        });

        let cli = GameTableLoopbackClient::connect_loopback(&format!("http://{addr}"))
            .unwrap_or_else(|e| panic!("connect: {e}"));
        let started = Instant::now();
        let res = cli.fetch_state(&mut ks, TableId(9), 0);
        let elapsed = started.elapsed();
        stop.store(true, AtomicOrdering::SeqCst);
        let _ = th.join();

        assert!(matches!(res, Err(RelayError::Io(_))));
        assert!(
            elapsed < Duration::from_secs(15),
            "fetch_state stalled too long ({elapsed:?}), expected <=5s poll timeout"
        );
    }
}
