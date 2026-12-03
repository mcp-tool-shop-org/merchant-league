//! Live League of Entropy `drand quicknet` multi-relay HTTPS client (HTTP API v2 + v1) and
//! XRPL consensus-anchored `[L_last ..= L_anchor]` resolver (Phase 4a Card 4a.2).
//!
//! # Security & Protocol Boundaries
//! - **v2 vs v1 API split:** Protocol Labs relays (`api*.drand.sh`) serve HTTP API `/v2` (which
//!   omits `randomness` on the wire), while `drand.cloudflare.com` serves legacy `/v1`. Both
//!   payloads are deserialized into `{ round, signature }` only — wire `randomness` is ignored,
//!   every signature is authenticated offline against [`league_core::DRAND_QUICKNET_PUBLIC_KEY`]
//!   (`bls-unchained-g1-rfc9380`), and randomness is derived locally as `SHA-256(signature)`.
//! - **Forged-signature failover:** If a relay returns HTTP `200` with a malformed, wrong-round,
//!   or cryptographically invalid BLS12-381 signature, the client rejects it and immediately fails
//!   over to the next relay (switching both operator ASN and API version on the first retry).
//! - **CDN 404 avoidance:** Before the first `GET` for `round`, the client sleeps locally until
//!   `t_round(round) * 1000 + 600ms` so edge CDNs never cache an early `404`.
//! - **Consensus `L_anchor` resolution:** Scans validated XRPL ledger headers via
//!   [`XrplRpcClient`] to pin `[L_last ..= L_anchor]` across any `sLCF_NoConsensusTime`
//!   intermediates, eliminating XRPL's 10-second `close_time_resolution` lookahead window.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use league_core::{
    DRAND_QUICKNET_SIGNATURE_BYTES, DrandBeaconAuthStatus, DrandLedgerAnchorProof, Turn,
    XrplLedgerHeaderRef, derive_drand_beacon, drand_quicknet_round_timestamp,
    drand_quicknet_signature_status, verify_drand_quicknet_anchored_beacon,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::StewardError;
use crate::testnet_submit::XrplRpcClient;

/// Hex chain hash for League of Entropy `drand quicknet` (`bls-unchained-g1-rfc9380`, `3s` period).
pub const DRAND_QUICKNET_CHAIN_HASH_HEX: &str =
    "52db9ba70e0cc0f6eaf7803dd07447a1f5477735fd3f661792ba94600c84e971";

/// Default per-request HTTP timeout in milliseconds (`2.5s`, Seed #71 Track B).
pub const DRAND_DEFAULT_TIMEOUT_MS: u64 = 2_500;

/// Default post-publication grace period in milliseconds (`+600ms`) slept locally before the
/// first `GET` so CDNs do not cache an early `404` for a just-published round.
pub const DRAND_DEFAULT_PUBLISH_GRACE_MS: u64 = 600;

/// Default retry backoff schedule in milliseconds between full relay rotation cycles.
pub const DRAND_DEFAULT_BACKOFF_MS: [u64; 4] = [750, 1_500, 3_000, 6_000];

/// Maximum HTTP response body accepted from a drand relay (`16 KiB`; real replies are ~200 B).
pub const DRAND_MAX_RESPONSE_BYTES: u64 = 16 * 1024;

/// drand HTTP relay API version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DrandApiVersion {
    /// League of Entropy HTTP API v2 (`/v2/chains/<chain_hash>/rounds/<round>`).
    V2,
    /// Legacy drand HTTP API v1 (`/<chain_hash>/public/<round>`, required for Cloudflare).
    V1,
}

impl DrandApiVersion {
    /// Formats the exact HTTPS URL for fetching `round` on `chain_hash_hex` from `base_url`.
    #[must_use]
    pub fn round_url(self, base_url: &str, chain_hash_hex: &str, round: u64) -> String {
        let trimmed = base_url.trim_end_matches('/');
        match self {
            Self::V2 => format!("{trimmed}/v2/chains/{chain_hash_hex}/rounds/{round}"),
            Self::V1 => format!("{trimmed}/{chain_hash_hex}/public/{round}"),
        }
    }

    /// Formats the exact HTTPS URL for fetching chain `/info` on `chain_hash_hex` from `base_url`.
    #[must_use]
    pub fn info_url(self, base_url: &str, chain_hash_hex: &str) -> String {
        let trimmed = base_url.trim_end_matches('/');
        match self {
            Self::V2 => format!("{trimmed}/v2/chains/{chain_hash_hex}/info"),
            Self::V1 => format!("{trimmed}/{chain_hash_hex}/info"),
        }
    }
}

impl fmt::Display for DrandApiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V2 => f.write_str("v2"),
            Self::V1 => f.write_str("v1"),
        }
    }
}

/// Configured League of Entropy HTTPS relay endpoint and API version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrandRelayEndpoint {
    /// Relay origin URL (e.g. `"https://api.drand.sh"`).
    pub base_url: String,
    /// HTTP API version supported by this relay (`V2` or `V1`).
    pub api_version: DrandApiVersion,
}

impl DrandRelayEndpoint {
    /// Constructs a relay endpoint descriptor.
    #[must_use]
    pub fn new(base_url: impl Into<String>, api_version: DrandApiVersion) -> Self {
        Self {
            base_url: base_url.into(),
            api_version,
        }
    }

    /// Formats the round fetch URL for `drand quicknet`.
    #[must_use]
    pub fn quicknet_round_url(&self, round: u64) -> String {
        self.api_version
            .round_url(&self.base_url, DRAND_QUICKNET_CHAIN_HASH_HEX, round)
    }

    /// Formats the chain info URL for `drand quicknet`.
    #[must_use]
    pub fn quicknet_info_url(&self) -> String {
        self.api_version
            .info_url(&self.base_url, DRAND_QUICKNET_CHAIN_HASH_HEX)
    }
}

/// Verified League of Entropy `quicknet` multi-relay failover pool ordered so the very first
/// retry switches both operator ASN (`Protocol Labs` -> `Cloudflare`) and API version (`v2` -> `v1`).
#[must_use]
pub fn default_drand_quicknet_relays() -> Vec<DrandRelayEndpoint> {
    vec![
        DrandRelayEndpoint::new("https://api.drand.sh", DrandApiVersion::V2),
        DrandRelayEndpoint::new("https://drand.cloudflare.com", DrandApiVersion::V1),
        DrandRelayEndpoint::new("https://api2.drand.sh", DrandApiVersion::V2),
        DrandRelayEndpoint::new("https://api3.drand.sh", DrandApiVersion::V2),
    ]
}

/// Raw HTTP response returned by [`DrandHttpTransport::get`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrandHttpResponse {
    /// HTTP status code (e.g. `200`, `404`, `429`, `503`).
    pub status: u16,
    /// UTF-8 response body capped at [`DRAND_MAX_RESPONSE_BYTES`].
    pub body: String,
}

/// Minimal synchronous HTTP `GET` transport trait so all drand failover logic is tested offline.
pub trait DrandHttpTransport {
    /// Issue an HTTP `GET` to `url` with a global deadline of `timeout`.
    fn get(&self, url: &str, timeout: Duration) -> Result<DrandHttpResponse, String>;
}

/// Production synchronous HTTPS transport backed by pooled `ureq 3.5` agents with
/// `https_only(true)`, zero redirects, global timeout, and a strict `16 KiB` body cap.
#[derive(Debug, Clone)]
pub struct UreqDrandTransport {
    https_only: bool,
    agents: Arc<Mutex<BTreeMap<Duration, ureq::Agent>>>,
}

impl Default for UreqDrandTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqDrandTransport {
    const MAX_CACHED_AGENTS: usize = 16;

    /// Constructs the production HTTPS-only transport (`https_only = true`, `max_redirects = 0`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_https_only(true)
    }

    #[cfg(test)]
    pub(crate) fn new_allow_http_for_loopback_test() -> Self {
        Self::with_https_only(false)
    }

    fn with_https_only(https_only: bool) -> Self {
        Self {
            https_only,
            agents: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn agent_for(&self, timeout: Duration) -> ureq::Agent {
        let mut cache = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = cache.get(&timeout) {
            return existing.clone();
        }
        if cache.len() >= Self::MAX_CACHED_AGENTS {
            cache.clear();
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .https_only(self.https_only)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .build()
            .new_agent();
        cache.insert(timeout, agent.clone());
        agent
    }

    #[cfg(test)]
    fn cached_agent_count(&self) -> usize {
        self.agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

impl DrandHttpTransport for UreqDrandTransport {
    fn get(&self, url: &str, timeout: Duration) -> Result<DrandHttpResponse, String> {
        let agent = self.agent_for(timeout);
        let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(DRAND_MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|e| e.to_string())?;
        Ok(DrandHttpResponse { status, body })
    }
}

/// Wall-clock & sleep abstraction for pre-poll grace delays and retry backoff.
pub trait DrandClock {
    /// Current UTC wall-clock timestamp in Unix milliseconds.
    fn now_unix_ms(&self) -> u64;

    /// Sleep for `duration`.
    fn sleep(&self, duration: Duration);
}

/// Real wall-clock implementation backed by [`SystemTime`] and [`std::thread::sleep`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDrandClock;

impl DrandClock for SystemDrandClock {
    fn now_unix_ms(&self) -> u64 {
        let Ok(since_epoch) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return 0;
        };
        u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
    }

    fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// Retry, timeout, and CDN grace policy for [`DrandQuicknetClient`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrandClientPolicy {
    /// Per-request global HTTP timeout (`default = 2_500ms`).
    pub request_timeout: Duration,
    /// Grace period past `t_round(r)` slept before first `GET` (`default = 600ms`).
    pub publish_grace_ms: u64,
    /// Base backoff delays in milliseconds between full relay rotation cycles
    /// (`default = [750, 1_500, 3_000, 6_000]`).
    pub backoff_schedule_ms: Vec<u64>,
    /// Maximum full rotation cycles across the relay pool (`default = 4`).
    pub max_cycles: usize,
}

impl Default for DrandClientPolicy {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_millis(DRAND_DEFAULT_TIMEOUT_MS),
            publish_grace_ms: DRAND_DEFAULT_PUBLISH_GRACE_MS,
            backoff_schedule_ms: DRAND_DEFAULT_BACKOFF_MS.to_vec(),
            max_cycles: 4,
        }
    }
}

/// Cryptographically authenticated drand `quicknet` round proof fetched from a relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrandBeaconProof {
    /// Authenticated `drand quicknet` round (`>= 1`).
    pub round: u64,
    /// Verified 48-byte compressed BLS12-381 G1 signature.
    pub signature: Vec<u8>,
    /// Locally derived `SHA-256(signature)` 32-byte turn beacon (wire `randomness` is ignored).
    pub turn_beacon: [u8; 32],
    /// Origin URL of the relay that served the verified signature.
    pub source_relay: String,
    /// API version (`V2` or `V1`) used to fetch the signature.
    pub source_api_version: DrandApiVersion,
    /// Total relay `GET` attempts made before obtaining this verified signature (`>= 1`).
    pub attempts: usize,
}

/// Minimal wire payload shared across drand HTTP API v2 (no `randomness`) and v1 (extra
/// `randomness` field ignored on deserialization).
#[derive(Debug, Deserialize)]
struct DrandWireBeacon {
    round: u64,
    signature: String,
}

/// Parses a drand v2 or v1 JSON response, enforces `wire.round == expected_round`, authenticates
/// the 48-byte BLS12-381 signature offline against [`league_core::DRAND_QUICKNET_PUBLIC_KEY`],
/// and derives `turn_beacon = SHA-256(signature)` locally.
pub fn parse_and_verify_drand_wire_json(
    expected_round: u64,
    body: &str,
) -> Result<(Vec<u8>, [u8; 32]), String> {
    let wire: DrandWireBeacon =
        serde_json::from_str(body).map_err(|e| format!("malformed drand JSON: {e}"))?;
    if wire.round != expected_round {
        return Err(format!(
            "relay returned drand round {}, expected {expected_round}",
            wire.round
        ));
    }
    let sig_bytes = hex::decode(wire.signature.trim())
        .map_err(|e| format!("malformed drand signature hex: {e}"))?;
    if sig_bytes.len() != DRAND_QUICKNET_SIGNATURE_BYTES {
        return Err(format!(
            "drand signature expected {DRAND_QUICKNET_SIGNATURE_BYTES} bytes, got {}",
            sig_bytes.len()
        ));
    }
    let DrandBeaconAuthStatus::Authenticated =
        drand_quicknet_signature_status(expected_round, &sig_bytes)
            .map_err(|e| format!("BLS12-381 verification failed: {e}"))?;
    let beacon = derive_drand_beacon(&sig_bytes).map_err(|e| e.to_string())?;
    Ok((sig_bytes, beacon))
}

fn deterministic_jittered_backoff_ms(base_ms: u64, round: u64, cycle_idx: usize) -> u64 {
    // Bounded deterministic +0..=15% jitter derived from `(round, cycle_idx)` so concurrent
    // tables spread retry bursts without adding an RNG dependency or breaking test determinism.
    let mix = round
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((cycle_idx as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let pct = mix % 16;
    base_ms.saturating_add((base_ms.saturating_mul(pct)) / 100)
}

/// Multi-relay `drand quicknet` client with pre-poll grace sleep, v2/v1 failover, and mandatory
/// offline BLS12-381 signature authentication.
pub struct DrandQuicknetClient<
    T: DrandHttpTransport = UreqDrandTransport,
    C: DrandClock = SystemDrandClock,
> {
    relays: Vec<DrandRelayEndpoint>,
    transport: T,
    clock: C,
    policy: DrandClientPolicy,
}

impl DrandQuicknetClient<UreqDrandTransport, SystemDrandClock> {
    /// Constructs the production client configured with [`default_drand_quicknet_relays`],
    /// HTTPS-only `ureq` transport, and [`DrandClientPolicy::default`].
    #[must_use]
    pub fn live() -> Self {
        Self {
            relays: default_drand_quicknet_relays(),
            transport: UreqDrandTransport::new(),
            clock: SystemDrandClock,
            policy: DrandClientPolicy::default(),
        }
    }
}

impl<T: DrandHttpTransport, C: DrandClock> DrandQuicknetClient<T, C> {
    /// Constructs a client from explicit relays, transport, clock, and retry policy.
    pub fn with_parts(
        relays: Vec<DrandRelayEndpoint>,
        transport: T,
        clock: C,
        policy: DrandClientPolicy,
    ) -> Result<Self, StewardError> {
        if relays.is_empty() {
            return Err(StewardError::DrandRelayFailed(
                "drand client requires at least one relay endpoint".into(),
            ));
        }
        if policy.max_cycles == 0 {
            return Err(StewardError::DrandRelayFailed(
                "drand client policy max_cycles must be >= 1".into(),
            ));
        }
        if policy.request_timeout.is_zero() {
            return Err(StewardError::DrandRelayFailed(
                "drand client policy request_timeout must be > 0".into(),
            ));
        }
        Ok(Self {
            relays,
            transport,
            clock,
            policy,
        })
    }

    /// Configured relay endpoints in rotation order.
    #[must_use]
    pub fn relays(&self) -> &[DrandRelayEndpoint] {
        &self.relays
    }

    /// Active client retry and grace-sleep policy.
    #[must_use]
    pub const fn policy(&self) -> &DrandClientPolicy {
        &self.policy
    }

    /// Fetches and cryptographically verifies `drand quicknet` `round`, sleeping until
    /// `t_round(round) * 1000 + publish_grace_ms` before the first `GET` and rotating across
    /// all configured relays on HTTP `404`/`429`/`5xx`, timeouts, or forged signatures.
    pub fn fetch_round(&self, round: u64) -> Result<DrandBeaconProof, StewardError> {
        let round_unix = drand_quicknet_round_timestamp(round)?;
        let ready_at_ms = round_unix
            .saturating_mul(1_000)
            .saturating_add(self.policy.publish_grace_ms);
        let now_ms = self.clock.now_unix_ms();
        if now_ms < ready_at_ms {
            self.clock
                .sleep(Duration::from_millis(ready_at_ms - now_ms));
        }

        let mut attempts: usize = 0;
        let mut errors: Vec<String> = Vec::new();

        for cycle in 0..self.policy.max_cycles {
            for relay in &self.relays {
                attempts += 1;
                let url = relay.quicknet_round_url(round);
                match self.transport.get(&url, self.policy.request_timeout) {
                    Ok(resp) if resp.status == 200 => {
                        match parse_and_verify_drand_wire_json(round, &resp.body) {
                            Ok((signature, turn_beacon)) => {
                                return Ok(DrandBeaconProof {
                                    round,
                                    signature,
                                    turn_beacon,
                                    source_relay: relay.base_url.clone(),
                                    source_api_version: relay.api_version,
                                    attempts,
                                });
                            }
                            Err(reason) => {
                                errors.push(format!(
                                    "{} ({}) invalid payload: {reason}",
                                    relay.base_url, relay.api_version
                                ));
                            }
                        }
                    }
                    Ok(resp) => {
                        errors.push(format!(
                            "{} ({}) HTTP {}",
                            relay.base_url, relay.api_version, resp.status
                        ));
                    }
                    Err(err) => {
                        errors.push(format!(
                            "{} ({}) transport error: {err}",
                            relay.base_url, relay.api_version
                        ));
                    }
                }
            }

            if cycle + 1 < self.policy.max_cycles && !self.policy.backoff_schedule_ms.is_empty() {
                let base_ms = self
                    .policy
                    .backoff_schedule_ms
                    .get(cycle)
                    .copied()
                    .unwrap_or_else(|| {
                        self.policy.backoff_schedule_ms.last().copied().unwrap_or(0)
                    });
                let wait_ms = deterministic_jittered_backoff_ms(base_ms, round, cycle);
                self.clock.sleep(Duration::from_millis(wait_ms));
            }
        }

        Err(StewardError::DrandRelayFailed(format!(
            "round {round} failed after {attempts} attempts across {} relays: {}",
            self.relays.len(),
            errors.join("; ")
        )))
    }

    /// Validates `anchor`, computes its consensus-anchored `r_target`, fetches that round from
    /// the multi-relay pool, and verifies the full anchored proof before returning.
    pub fn fetch_anchored_beacon(
        &self,
        anchor: &DrandLedgerAnchorProof,
    ) -> Result<DrandBeaconProof, StewardError> {
        let target_round = anchor.target_drand_round()?;
        let proof = self.fetch_round(target_round)?;
        let DrandBeaconAuthStatus::Authenticated = verify_drand_quicknet_anchored_beacon(
            anchor,
            Turn(1),
            proof.round,
            &proof.signature,
            proof.turn_beacon,
        )?;
        Ok(proof)
    }

    /// Convenience adapter matching `StewardTableCoordinator`'s `FnMut(u64) -> Result<Vec<u8>, StewardError>`
    /// beacon-provider signature.
    pub fn fetch_round_signature(&self, round: u64) -> Result<Vec<u8>, StewardError> {
        Ok(self.fetch_round(round)?.signature)
    }
}

/// Parses an XRPL `ledger` JSON-RPC `result` object into a validated [`XrplLedgerHeaderRef`].
///
/// Refuses unvalidated replies (`validated != true`) and missing/malformed header fields.
pub fn parse_validated_ledger_header_json(
    reply: &Value,
) -> Result<XrplLedgerHeaderRef, StewardError> {
    let validated = reply
        .get("validated")
        .and_then(Value::as_bool)
        .or_else(|| {
            reply
                .get("ledger")
                .and_then(|l| l.get("validated"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    if !validated {
        return Err(StewardError::DrandAnchorFailed(
            "ledger RPC response is not validated (validated != true)".into(),
        ));
    }

    let ledger = reply.get("ledger").ok_or_else(|| {
        StewardError::DrandAnchorFailed("ledger RPC response missing ledger object".into())
    })?;

    let ledger_index = ledger
        .get("ledger_index")
        .and_then(Value::as_u64)
        .or_else(|| {
            ledger
                .get("ledger_index")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
        })
        .or_else(|| reply.get("ledger_index").and_then(Value::as_u64))
        .ok_or_else(|| {
            StewardError::DrandAnchorFailed("ledger header missing ledger_index".into())
        })?;

    let ledger_hash = ledger
        .get("ledger_hash")
        .and_then(Value::as_str)
        .or_else(|| ledger.get("hash").and_then(Value::as_str))
        .or_else(|| reply.get("ledger_hash").and_then(Value::as_str))
        .ok_or_else(|| {
            StewardError::DrandAnchorFailed(format!(
                "ledger {ledger_index} header missing ledger_hash"
            ))
        })?
        .to_ascii_uppercase();

    let parent_hash = ledger
        .get("parent_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            StewardError::DrandAnchorFailed(format!(
                "ledger {ledger_index} header missing parent_hash"
            ))
        })?
        .to_ascii_uppercase();

    let close_time_ripple = ledger
        .get("close_time")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            StewardError::DrandAnchorFailed(format!(
                "ledger {ledger_index} header missing close_time"
            ))
        })?;

    let close_time_resolution = ledger
        .get("close_time_resolution")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| {
            StewardError::DrandAnchorFailed(format!(
                "ledger {ledger_index} header missing close_time_resolution"
            ))
        })?;

    let close_flags = ledger
        .get("close_flags")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    Ok(XrplLedgerHeaderRef {
        ledger_index,
        ledger_hash,
        parent_hash,
        close_time_ripple,
        close_time_resolution,
        close_flags,
    })
}

/// Fetches one validated XRPL ledger header by sequence via [`XrplRpcClient`].
pub fn fetch_validated_ledger_header_rpc<C: XrplRpcClient>(
    client: &C,
    ledger_index: u64,
) -> Result<XrplLedgerHeaderRef, StewardError> {
    let reply = client.rpc_call(
        "ledger",
        json!({
            "ledger_index": ledger_index,
            "transactions": false,
            "expand": false
        }),
    )?;
    let header = parse_validated_ledger_header_json(&reply)?;
    if header.ledger_index != ledger_index {
        return Err(StewardError::DrandAnchorFailed(format!(
            "requested ledger {ledger_index}, server returned ledger {}",
            header.ledger_index
        )));
    }
    Ok(header)
}

/// Scans contiguous validated XRPL ledger headers starting at `start_ledger_index` to pin the
/// exact `[L_last ..= L_anchor]` [`DrandLedgerAnchorProof`] for `commit_close_unix`.
///
/// - `start_ledger_index` must have `T_close_unix <= commit_close_unix` (proving `L_last` is
///   found without missing the cutoff boundary).
/// - Every ledger with `T_close_unix <= commit_close_unix` updates `L_last`.
/// - Once `T_close_unix > commit_close_unix`, every ledger with `sLCF_NoConsensusTime`
///   (`close_flags & 0x01 != 0`) is pinned in sequence until the **first** consensus-time ledger
///   (`close_flags & 0x01 == 0`), which becomes `L_anchor`.
pub fn resolve_drand_ledger_anchor<C: XrplRpcClient>(
    client: &C,
    commit_close_unix: u64,
    start_ledger_index: u64,
    max_scan_ledgers: u32,
) -> Result<DrandLedgerAnchorProof, StewardError> {
    if max_scan_ledgers < 2 {
        return Err(StewardError::DrandAnchorFailed(
            "resolve_drand_ledger_anchor requires max_scan_ledgers >= 2".into(),
        ));
    }

    let mut l_last: Option<XrplLedgerHeaderRef> = None;
    let mut post_cutoff: Vec<XrplLedgerHeaderRef> = Vec::new();

    for step in 0..u64::from(max_scan_ledgers) {
        let seq = start_ledger_index
            .checked_add(step)
            .ok_or_else(|| StewardError::DrandAnchorFailed("ledger_index scan overflow".into()))?;
        let header = fetch_validated_ledger_header_rpc(client, seq)?;
        let close_unix = header.close_time_unix()?;

        if post_cutoff.is_empty() {
            if close_unix <= commit_close_unix {
                l_last = Some(header);
                continue;
            }
            let Some(last_eligible) = l_last.take() else {
                return Err(StewardError::DrandAnchorFailed(format!(
                    "start_ledger_index {start_ledger_index} already closed at {close_unix} > commit_close_unix {commit_close_unix}; cannot anchor L_last"
                )));
            };
            let is_anchor = !header.has_no_consensus_time();
            post_cutoff.push(last_eligible);
            post_cutoff.push(header);
            if is_anchor {
                let proof = DrandLedgerAnchorProof {
                    commit_close_unix,
                    headers: post_cutoff,
                };
                let _ = proof.validate_chain()?;
                return Ok(proof);
            }
        } else {
            let is_anchor = !header.has_no_consensus_time();
            post_cutoff.push(header);
            if is_anchor {
                let proof = DrandLedgerAnchorProof {
                    commit_close_unix,
                    headers: post_cutoff,
                };
                let _ = proof.validate_chain()?;
                return Ok(proof);
            }
        }
    }

    Err(StewardError::DrandAnchorFailed(format!(
        "exhausted max_scan_ledgers={max_scan_ledgers} from ledger {start_ledger_index} without finding consensus-time L_anchor past {commit_close_unix}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use league_core::{
        DRAND_QUICKNET_GENESIS_UNIX, XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME, XRPL_RIPPLE_EPOCH_UNIX,
    };
    use league_ledger::TESTNET_NETWORK_ID;
    use league_ledger::client::{Testnet, Transport};
    use league_standalone::STANDALONE_NETWORK_ID;
    use league_standalone::client::StandAlone;
    use sha2::{Digest, Sha256};

    const VECTORS_JSON: &str =
        include_str!("../../league-core/tests/vectors/drand_quicknet_vectors.json");

    #[derive(Deserialize)]
    struct QuicknetVector {
        round: u64,
        randomness: String,
        signature: String,
    }

    #[derive(Deserialize)]
    struct QuicknetVectorFile {
        beacons: Vec<QuicknetVector>,
    }

    fn vector_for(round: u64) -> QuicknetVector {
        let parsed: QuicknetVectorFile = serde_json::from_str(VECTORS_JSON)
            .unwrap_or_else(|e| panic!("vectors json parse: {e}"));
        parsed
            .beacons
            .into_iter()
            .find(|v| v.round == round)
            .unwrap_or_else(|| panic!("missing quicknet vector round {round}"))
    }

    struct MockClock {
        now_ms: Cell<u64>,
        sleeps_ms: RefCell<Vec<u64>>,
    }

    impl MockClock {
        fn new(start_ms: u64) -> Self {
            Self {
                now_ms: Cell::new(start_ms),
                sleeps_ms: RefCell::new(Vec::new()),
            }
        }

        fn recorded_sleeps(&self) -> Vec<u64> {
            self.sleeps_ms.borrow().clone()
        }
    }

    impl DrandClock for MockClock {
        fn now_unix_ms(&self) -> u64 {
            self.now_ms.get()
        }

        fn sleep(&self, duration: Duration) {
            let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
            self.sleeps_ms.borrow_mut().push(ms);
            self.now_ms.set(self.now_ms.get().saturating_add(ms));
        }
    }

    struct MockHttpTransport {
        responses: RefCell<VecDeque<Result<DrandHttpResponse, String>>>,
        requested_urls: RefCell<Vec<String>>,
    }

    impl MockHttpTransport {
        fn new(responses: Vec<Result<DrandHttpResponse, String>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                requested_urls: RefCell::new(Vec::new()),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.requested_urls.borrow().clone()
        }
    }

    impl DrandHttpTransport for MockHttpTransport {
        fn get(&self, url: &str, _timeout: Duration) -> Result<DrandHttpResponse, String> {
            self.requested_urls.borrow_mut().push(url.to_string());
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("unexpected extra GET".into()))
        }
    }

    fn hash_hex(seed: u64) -> String {
        hex::encode_upper(Sha256::digest(seed.to_be_bytes()))
    }

    fn ledger_reply(seq: u64, close_unix: u64, res: u32, flags: u32, validated: bool) -> Value {
        json!({
            "validated": validated,
            "ledger_index": seq,
            "ledger": {
                "ledger_index": seq.to_string(),
                "ledger_hash": hash_hex(seq),
                "parent_hash": hash_hex(seq - 1),
                "close_time": close_unix - XRPL_RIPPLE_EPOCH_UNIX,
                "close_time_resolution": res,
                "close_flags": flags,
            }
        })
    }

    struct ScriptedRpcTransport {
        replies: RefCell<VecDeque<Value>>,
    }

    impl ScriptedRpcTransport {
        fn new(replies: Vec<Value>) -> Self {
            Self {
                replies: RefCell::new(replies.into()),
            }
        }
    }

    impl Transport for ScriptedRpcTransport {
        fn post(&self, _url: &str, _body: &Value) -> Result<Value, String> {
            self.replies
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "exhausted scripted RPC replies".into())
        }
    }

    #[test]
    fn default_relays_and_url_formatting_match_v2_and_v1_spec() {
        let relays = default_drand_quicknet_relays();
        assert_eq!(relays.len(), 4);
        assert_eq!(relays[0].base_url, "https://api.drand.sh");
        assert_eq!(relays[0].api_version, DrandApiVersion::V2);
        assert_eq!(relays[1].base_url, "https://drand.cloudflare.com");
        assert_eq!(relays[1].api_version, DrandApiVersion::V1);
        assert_eq!(relays[2].base_url, "https://api2.drand.sh");
        assert_eq!(relays[3].base_url, "https://api3.drand.sh");
        assert_eq!(DrandApiVersion::V2.to_string(), "v2");
        assert_eq!(DrandApiVersion::V1.to_string(), "v1");

        assert_eq!(
            relays[0].quicknet_round_url(42),
            format!("https://api.drand.sh/v2/chains/{DRAND_QUICKNET_CHAIN_HASH_HEX}/rounds/42")
        );
        assert_eq!(
            relays[0].quicknet_info_url(),
            format!("https://api.drand.sh/v2/chains/{DRAND_QUICKNET_CHAIN_HASH_HEX}/info")
        );
        assert_eq!(
            relays[1].quicknet_round_url(42),
            format!("https://drand.cloudflare.com/{DRAND_QUICKNET_CHAIN_HASH_HEX}/public/42")
        );
        assert_eq!(
            relays[1].quicknet_info_url(),
            format!("https://drand.cloudflare.com/{DRAND_QUICKNET_CHAIN_HASH_HEX}/info")
        );

        let live = DrandQuicknetClient::live();
        assert_eq!(live.relays().len(), 4);
        assert_eq!(
            live.policy().publish_grace_ms,
            DRAND_DEFAULT_PUBLISH_GRACE_MS
        );
        assert!(SystemDrandClock.now_unix_ms() > 0);
        SystemDrandClock.sleep(Duration::ZERO);
    }

    #[test]
    fn parse_wire_json_handles_v2_ignores_poisoned_v1_randomness_and_rejects_forgeries() {
        let v = vector_for(7);
        // v2 omits `randomness` on the wire.
        let v2_json = json!({ "round": 7, "signature": v.signature }).to_string();
        let (sig, beacon) = parse_and_verify_drand_wire_json(7, &v2_json)
            .unwrap_or_else(|e| panic!("v2 parse failed: {e}"));
        assert_eq!(sig.len(), DRAND_QUICKNET_SIGNATURE_BYTES);
        assert_eq!(hex::encode(beacon), v.randomness);

        // v1 includes `randomness` — even if a relay lies about `randomness`, local SHA-256(sig) wins.
        let poisoned_v1_json = json!({
            "round": 7,
            "randomness": "ff".repeat(32),
            "signature": v.signature
        })
        .to_string();
        let (_, v1_beacon) = parse_and_verify_drand_wire_json(7, &poisoned_v1_json)
            .unwrap_or_else(|e| panic!("v1 parse failed: {e}"));
        assert_eq!(hex::encode(v1_beacon), v.randomness);

        // Wrong round, bad hex, wrong length, invalid JSON, forged BLS signature all fail.
        assert!(parse_and_verify_drand_wire_json(8, &v2_json).is_err());
        assert!(parse_and_verify_drand_wire_json(7, "not-json").is_err());
        assert!(
            parse_and_verify_drand_wire_json(
                7,
                &json!({ "round": 7, "signature": "zzzz" }).to_string()
            )
            .is_err()
        );
        assert!(
            parse_and_verify_drand_wire_json(
                7,
                &json!({ "round": 7, "signature": "aa".repeat(32) }).to_string()
            )
            .is_err()
        );
        let mut forged = hex::decode(&v.signature).unwrap_or_else(|e| panic!("hex: {e}"));
        forged[0] ^= 0x01;
        assert!(
            parse_and_verify_drand_wire_json(
                7,
                &json!({ "round": 7, "signature": hex::encode(forged) }).to_string()
            )
            .is_err()
        );
    }

    #[test]
    fn client_sleeps_publish_grace_and_fails_over_from_forged_v2_to_valid_v1_cloudflare() {
        let v = vector_for(9);
        let mut forged = hex::decode(&v.signature).unwrap_or_else(|e| panic!("hex: {e}"));
        forged[10] ^= 0x80;
        let forged_v2 = json!({ "round": 9, "signature": hex::encode(forged) }).to_string();
        let valid_v1 = json!({
            "round": 9,
            "randomness": "00".repeat(32),
            "signature": v.signature
        })
        .to_string();

        let round_9_unix =
            drand_quicknet_round_timestamp(9).unwrap_or_else(|e| panic!("round 9 ts: {e}"));
        let clock = MockClock::new(round_9_unix * 1_000 + 150);
        let transport = MockHttpTransport::new(vec![
            Ok(DrandHttpResponse {
                status: 200,
                body: forged_v2,
            }),
            Ok(DrandHttpResponse {
                status: 200,
                body: valid_v1,
            }),
        ]);
        let client = DrandQuicknetClient::with_parts(
            default_drand_quicknet_relays(),
            transport,
            clock,
            DrandClientPolicy::default(),
        )
        .unwrap_or_else(|e| panic!("client: {e}"));

        let proof = client
            .fetch_round(9)
            .unwrap_or_else(|e| panic!("fetch_round 9 failed: {e}"));
        assert_eq!(proof.round, 9);
        assert_eq!(hex::encode(proof.turn_beacon), v.randomness);
        assert_eq!(proof.source_relay, "https://drand.cloudflare.com");
        assert_eq!(proof.source_api_version, DrandApiVersion::V1);
        assert_eq!(proof.attempts, 2);

        // Pre-poll grace sleep waited exact remaining `600 - 150 = 450ms`.
        assert_eq!(client.clock.recorded_sleeps(), vec![450]);
        let urls = client.transport.urls();
        assert_eq!(urls.len(), 2);
        assert!(urls[0].starts_with("https://api.drand.sh/v2/chains/"));
        assert!(urls[1].starts_with("https://drand.cloudflare.com/"));
    }

    #[test]
    fn client_rotates_on_404_429_503_timeout_with_backoff_and_fails_cleanly_when_exhausted() {
        let v = vector_for(12);
        let valid_v2 = json!({ "round": 12, "signature": v.signature }).to_string();
        let round_12_unix =
            drand_quicknet_round_timestamp(12).unwrap_or_else(|e| panic!("round 12 ts: {e}"));
        let clock = MockClock::new(round_12_unix * 1_000 + 1_000);
        let transport = MockHttpTransport::new(vec![
            Ok(DrandHttpResponse {
                status: 404,
                body: "not found".into(),
            }),
            Ok(DrandHttpResponse {
                status: 429,
                body: "rate limited".into(),
            }),
            Ok(DrandHttpResponse {
                status: 503,
                body: "unavailable".into(),
            }),
            Err("connection timed out".into()),
            Ok(DrandHttpResponse {
                status: 200,
                body: valid_v2,
            }),
        ]);
        let client = DrandQuicknetClient::with_parts(
            default_drand_quicknet_relays(),
            transport,
            clock,
            DrandClientPolicy::default(),
        )
        .unwrap_or_else(|e| panic!("client: {e}"));

        let sig = client
            .fetch_round_signature(12)
            .unwrap_or_else(|e| panic!("fetch cycle 2 failed: {e}"));
        assert_eq!(hex::encode(sig), v.signature);
        let sleeps = client.clock.recorded_sleeps();
        assert_eq!(sleeps.len(), 1);
        assert!((750..=863).contains(&sleeps[0]));

        // Exhaustion across all cycles returns `DrandRelayFailed`.
        let exhausted = DrandQuicknetClient::with_parts(
            vec![DrandRelayEndpoint::new(
                "https://api.drand.sh",
                DrandApiVersion::V2,
            )],
            MockHttpTransport::new(vec![
                Ok(DrandHttpResponse {
                    status: 503,
                    body: String::new(),
                }),
                Ok(DrandHttpResponse {
                    status: 503,
                    body: String::new(),
                }),
            ]),
            MockClock::new(round_12_unix * 1_000 + 2_000),
            DrandClientPolicy {
                max_cycles: 2,
                backoff_schedule_ms: vec![750],
                ..DrandClientPolicy::default()
            },
        )
        .unwrap_or_else(|e| panic!("exhausted client: {e}"));
        assert!(matches!(
            exhausted.fetch_round(12),
            Err(StewardError::DrandRelayFailed(_))
        ));

        // Constructor guards.
        assert!(matches!(
            DrandQuicknetClient::with_parts(
                vec![],
                MockHttpTransport::new(vec![]),
                MockClock::new(0),
                DrandClientPolicy::default()
            ),
            Err(StewardError::DrandRelayFailed(_))
        ));
        assert!(matches!(
            DrandQuicknetClient::with_parts(
                default_drand_quicknet_relays(),
                MockHttpTransport::new(vec![]),
                MockClock::new(0),
                DrandClientPolicy {
                    max_cycles: 0,
                    ..DrandClientPolicy::default()
                }
            ),
            Err(StewardError::DrandRelayFailed(_))
        ));
        assert!(matches!(
            DrandQuicknetClient::with_parts(
                default_drand_quicknet_relays(),
                MockHttpTransport::new(vec![]),
                MockClock::new(0),
                DrandClientPolicy {
                    request_timeout: Duration::ZERO,
                    ..DrandClientPolicy::default()
                }
            ),
            Err(StewardError::DrandRelayFailed(_))
        ));
    }

    #[test]
    fn ureq_drand_transport_enforces_https_only_and_reads_loopback_response() {
        // Production constructor refuses plain http:// without touching the network.
        let prod = UreqDrandTransport::default();
        let err = prod.get(
            "http://127.0.0.1:1/v2/chains/x/rounds/1",
            Duration::from_secs(1),
        );
        assert!(err.is_err());

        // Loopback HTTP server verifies real ureq GET + status + body limit handling.
        let v = vector_for(5);
        let payload = json!({ "round": 5, "signature": v.signature }).to_string();
        let listener =
            TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind loopback: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("local addr: {e}"));
        let body_clone = payload.clone();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 1024];
                    let _ = stream.read(&mut req_buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_clone.len(),
                        body_clone
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let test_transport = UreqDrandTransport::new_allow_http_for_loopback_test();
        let url = format!("http://{addr}/v2/chains/{DRAND_QUICKNET_CHAIN_HASH_HEX}/rounds/5");
        let resp = test_transport
            .get(&url, Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("loopback ureq GET failed: {e}"));
        assert_eq!(test_transport.cached_agent_count(), 1);
        let resp2 = test_transport
            .get(&url, Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("loopback ureq second GET failed: {e}"));
        assert_eq!(test_transport.cached_agent_count(), 1);
        let _ = test_transport.agent_for(Duration::from_secs(5));
        assert_eq!(test_transport.cached_agent_count(), 2);
        let _ = handle.join();
        assert_eq!(resp.status, 200);
        assert_eq!(resp2.status, 200);
        assert_eq!(resp.body, payload);
        let (_, beacon) = parse_and_verify_drand_wire_json(5, &resp.body)
            .unwrap_or_else(|e| panic!("verify loopback body: {e}"));
        assert_eq!(hex::encode(beacon), v.randomness);
    }

    #[test]
    fn resolve_drand_ledger_anchor_skips_no_consensus_intermediates_and_fetches_target_round() {
        let base_unix = DRAND_QUICKNET_GENESIS_UNIX + 6;
        // Ledgers:
        // 500: T = G+3 (<= commit_close G+6)
        // 501: T = G+6 (<= commit_close G+6) -> L_last
        // 502: T = G+7 (> commit_close, sLCF_NoConsensusTime=1) -> pinned intermediate
        // 503: T = G+12 (> commit_close, close_flags=0, R=10) -> L_anchor
        // T_min_beacon = max(G+6+15, G+12+5+6) = G+23 -> target_round = 9 (t = G+24).
        let testnet_transport = ScriptedRpcTransport::new(vec![
            json!({ "result": { "info": { "network_id": TESTNET_NETWORK_ID } } }),
            json!({ "result": ledger_reply(500, base_unix - 3, 10, 0, true) }),
            json!({ "result": ledger_reply(501, base_unix, 10, 0, true) }),
            json!({ "result": ledger_reply(502, base_unix + 1, 10, XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME, true) }),
            json!({ "result": ledger_reply(503, base_unix + 6, 10, 0, true) }),
        ]);
        let testnet = Testnet::with_transport(
            testnet_transport,
            "https://s.altnet.rippletest.net:51234",
            "https://faucet.altnet.rippletest.net/accounts",
        )
        .unwrap_or_else(|e| panic!("testnet connect: {e}"));

        let anchor = resolve_drand_ledger_anchor(&testnet, base_unix, 500, 10)
            .unwrap_or_else(|e| panic!("resolve anchor: {e}"));
        assert_eq!(anchor.headers.len(), 3);
        assert_eq!(anchor.headers[0].ledger_index, 501);
        assert_eq!(anchor.headers[1].ledger_index, 502);
        assert_eq!(anchor.headers[2].ledger_index, 503);
        assert_eq!(anchor.target_drand_round(), Ok(9));

        // Fetch anchored beacon through DrandQuicknetClient.
        let v9 = vector_for(9);
        let round_9_unix =
            drand_quicknet_round_timestamp(9).unwrap_or_else(|e| panic!("round 9 ts: {e}"));
        let client = DrandQuicknetClient::with_parts(
            default_drand_quicknet_relays(),
            MockHttpTransport::new(vec![Ok(DrandHttpResponse {
                status: 200,
                body: json!({ "round": 9, "signature": v9.signature }).to_string(),
            })]),
            MockClock::new(round_9_unix * 1_000 + 700),
            DrandClientPolicy::default(),
        )
        .unwrap_or_else(|e| panic!("client: {e}"));
        let proof = client
            .fetch_anchored_beacon(&anchor)
            .unwrap_or_else(|e| panic!("fetch_anchored_beacon: {e}"));
        assert_eq!(proof.round, 9);
        assert_eq!(hex::encode(proof.turn_beacon), v9.randomness);

        // Also works over StandAlone<T> via XrplRpcClient (direct 2-header [L_last, L_anchor]).
        let sa_transport = ScriptedRpcTransport::new(vec![
            json!({ "result": { "info": { "network_id": STANDALONE_NETWORK_ID, "validation_quorum": 0, "peers": 0, "server_state": "full" } } }),
            json!({ "result": ledger_reply(20, base_unix, 10, 0, true) }),
            json!({ "result": ledger_reply(21, base_unix + 4, 10, 0, true) }),
        ]);
        let standalone = StandAlone::with_transport("http://127.0.0.1:5005", sa_transport)
            .unwrap_or_else(|e| panic!("standalone connect: {e}"));
        let sa_anchor = resolve_drand_ledger_anchor(&standalone, base_unix, 20, 4)
            .unwrap_or_else(|e| panic!("standalone anchor: {e}"));
        assert_eq!(sa_anchor.headers.len(), 2);
        assert_eq!(sa_anchor.target_drand_round(), Ok(8));
    }

    #[test]
    fn resolve_drand_ledger_anchor_rejects_unvalidated_past_start_mismatch_and_exhaustion() {
        let base_unix = DRAND_QUICKNET_GENESIS_UNIX + 6;

        // 1. Unvalidated reply fails closed.
        assert!(matches!(
            parse_validated_ledger_header_json(&ledger_reply(10, base_unix, 10, 0, false)),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        // 2. Missing ledger object or fields fail closed.
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({ "validated": true })),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({ "validated": true, "ledger": {} })),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({
                "validated": true,
                "ledger": { "ledger_index": 10 }
            })),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({
                "validated": true,
                "ledger": { "ledger_index": 10, "ledger_hash": hash_hex(10) }
            })),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({
                "validated": true,
                "ledger": {
                    "ledger_index": 10,
                    "ledger_hash": hash_hex(10),
                    "parent_hash": hash_hex(9)
                }
            })),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            parse_validated_ledger_header_json(&json!({
                "validated": true,
                "ledger": {
                    "ledger_index": 10,
                    "ledger_hash": hash_hex(10),
                    "parent_hash": hash_hex(9),
                    "close_time": 100
                }
            })),
            Err(StewardError::DrandAnchorFailed(_))
        ));

        // 3. start_ledger_index already > commit_close_unix fails closed.
        let t_late = ScriptedRpcTransport::new(vec![
            json!({ "result": { "info": { "network_id": TESTNET_NETWORK_ID } } }),
            json!({ "result": ledger_reply(10, base_unix + 1, 10, 0, true) }),
        ]);
        let client_late = Testnet::with_transport(
            t_late,
            "https://s.altnet.rippletest.net:51234",
            "https://faucet.altnet.rippletest.net/accounts",
        )
        .unwrap_or_else(|e| panic!("connect: {e}"));
        assert!(matches!(
            resolve_drand_ledger_anchor(&client_late, base_unix, 10, 4),
            Err(StewardError::DrandAnchorFailed(_))
        ));
        assert!(matches!(
            resolve_drand_ledger_anchor(&client_late, base_unix, 10, 1),
            Err(StewardError::DrandAnchorFailed(_))
        ));

        // 4. Server returning wrong ledger_index fails closed.
        let t_mismatch = ScriptedRpcTransport::new(vec![
            json!({ "result": { "info": { "network_id": TESTNET_NETWORK_ID } } }),
            json!({ "result": ledger_reply(11, base_unix, 10, 0, true) }),
        ]);
        let client_mismatch = Testnet::with_transport(
            t_mismatch,
            "https://s.altnet.rippletest.net:51234",
            "https://faucet.altnet.rippletest.net/accounts",
        )
        .unwrap_or_else(|e| panic!("connect: {e}"));
        assert!(matches!(
            fetch_validated_ledger_header_rpc(&client_mismatch, 10),
            Err(StewardError::DrandAnchorFailed(_))
        ));

        // 5. Scan exhaustion (only sLCF_NoConsensusTime ledgers found) fails closed.
        let t_exhaust = ScriptedRpcTransport::new(vec![
            json!({ "result": { "info": { "network_id": TESTNET_NETWORK_ID } } }),
            json!({ "result": ledger_reply(30, base_unix, 10, 0, true) }),
            json!({ "result": ledger_reply(31, base_unix + 1, 10, XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME, true) }),
            json!({ "result": ledger_reply(32, base_unix + 2, 10, XRPL_CLOSE_FLAG_NO_CONSENSUS_TIME, true) }),
        ]);
        let client_exhaust = Testnet::with_transport(
            t_exhaust,
            "https://s.altnet.rippletest.net:51234",
            "https://faucet.altnet.rippletest.net/accounts",
        )
        .unwrap_or_else(|e| panic!("connect: {e}"));
        assert!(matches!(
            resolve_drand_ledger_anchor(&client_exhaust, base_unix, 30, 3),
            Err(StewardError::DrandAnchorFailed(_))
        ));
    }
}
