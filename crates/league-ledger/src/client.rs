//! A small JSON-RPC client for the XRPL Testnet, and nothing else.
//!
//! Transactions are built and signed with xrpl-rust (vendored, patched; see
//! `vendor/xrpl-rust/VENDORED.md`). xrpl-rust's own network clients are left
//! out of the build, so submission goes through this client:
//!
//! - [`Testnet::connect`] checks the server's network id before anything is
//!   sent ([`require_testnet`](crate::require_testnet)).
//! - [`Testnet::submit`] fills in the sequence, fee and expiry, signs,
//!   computes the transaction's hash **locally**, submits, and waits for the
//!   result in a validated ledger. The hash is known before submission and
//!   is the receipt's key, so a `tec` result has its hash too.
//!
//! The HTTP layer sits behind [`Transport`], so everything above it can be
//! tested without a network.

use crate::{
    NotTestnet, TESTNET_FAUCET, TESTNET_JSON_RPC, TESTNET_REQUIRED_AMENDMENTS,
    TESTNET_RETIRED_CORE_FEATURES, TESTNET_RPC_ENDPOINTS,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha512};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use strum::IntoEnumIterator;
use xrpl::core::binarycodec::encode;
use xrpl::models::transactions::Transaction;
use xrpl::models::{Model, XRPAmount};
use xrpl::wallet::Wallet;

/// Posts a JSON body to a URL and returns the JSON reply.
pub trait Transport {
    /// Send `body` to `url`.
    fn post(&self, url: &str, body: &Json) -> Result<Json, String>;
}

/// The real transport: HTTPS through a pooled keep-alive `ureq` agent.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ureq;

const MAX_UREQ_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_UREQ_ERROR_BODY_BYTES: u64 = 4096;

fn pooled_ureq_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into()
    })
}

impl Transport for Ureq {
    fn post(&self, url: &str, body: &Json) -> Result<Json, String> {
        let mut resp = pooled_ureq_agent()
            .post(url)
            .send_json(body)
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status >= 400 {
            let snippet = resp
                .body_mut()
                .with_config()
                .limit(MAX_UREQ_ERROR_BODY_BYTES)
                .lossy_utf8(true)
                .read_to_string()
                .unwrap_or_default();
            let preview: String = snippet.chars().take(200).collect();
            let detail = preview.trim();
            return Err(if detail.is_empty() {
                format!("HTTP status {status}")
            } else {
                format!("HTTP status {status}: {detail}")
            });
        }
        resp.body_mut()
            .with_config()
            .limit(MAX_UREQ_RESPONSE_BYTES)
            .read_json()
            .map_err(|e| e.to_string())
    }
}

/// Something went wrong talking to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    /// The server is not the Testnet.
    NotTestnet(NotTestnet),
    /// The request could not be sent or the reply read.
    Transport(String),
    /// The server answered with an error.
    Rpc {
        /// The method called.
        method: String,
        /// The server's error code.
        error: String,
    },
    /// The reply did not have the expected shape.
    Reply(String),
    /// xrpl-rust could not build, sign or encode the transaction.
    Build(String),
    /// A seed the game will not use: only ed25519 (`sEd...`) seeds.
    NotEd25519,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LedgerError::NotTestnet(e) => write!(f, "{e}"),
            LedgerError::Transport(e) => write!(f, "could not reach the Testnet: {e}"),
            LedgerError::Rpc { method, error } => write!(f, "{method} failed: {error}"),
            LedgerError::Reply(e) => write!(f, "unexpected reply: {e}"),
            LedgerError::Build(e) => write!(f, "could not build the transaction: {e}"),
            LedgerError::NotEd25519 => {
                f.write_str("not an ed25519 seed (sEd...); the game uses ed25519 accounts only")
            }
        }
    }
}

impl std::error::Error for LedgerError {}

impl LedgerError {
    /// Stable `SCREAMING_SNAKE_CASE` error identifier (`SHIP_GATE.md` `:26`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotTestnet(e) => e.code(),
            Self::Transport(_) => "LEDGER_TRANSPORT",
            Self::Rpc { .. } => "LEDGER_RPC",
            Self::Reply(_) => "LEDGER_BAD_REPLY",
            Self::Build(_) => "LEDGER_TX_BUILD",
            Self::NotEd25519 => "NOT_ED25519_SEED",
        }
    }
}

impl crate::ToStructuredError for LedgerError {
    fn to_structured_error(&self) -> crate::StructuredError {
        match self {
            Self::NotTestnet(e) => e.to_structured_error(),
            Self::Transport(msg) => crate::StructuredError::new(
                self.code(),
                "could not reach the Testnet",
                "check Testnet connectivity and retry once the JSON-RPC endpoint is reachable",
                true,
            )
            .with_cause(msg),
            Self::Rpc { method, error } => {
                let retryable =
                    matches!(error.as_str(), "tooBusy" | "slowDown" | "noCurrent" | "noNetwork");
                crate::StructuredError::new(
                    self.code(),
                    format!("{method} failed"),
                    "inspect the XRPL Testnet RPC method parameters and error code; retry only on transient server load",
                    retryable,
                )
                .with_cause(error)
            }
            Self::Reply(msg) => crate::StructuredError::new(
                self.code(),
                "unexpected reply",
                "verify the XRPL Testnet server_info, faucet, or transaction response matches rippled JSON-RPC format",
                false,
            )
            .with_cause(msg),
            Self::Build(msg) => crate::StructuredError::new(
                self.code(),
                "could not build the transaction",
                "check the ed25519 seed encoding and transaction fields before signing",
                false,
            )
            .with_cause(msg),
            Self::NotEd25519 => crate::StructuredError::new(
                self.code(),
                self.to_string(),
                "use an ed25519 XRPL Testnet seed (sEd...) rather than a secp256k1 seed",
                false,
            ),
        }
    }
}

/// A seed returned by the faucet. Never printed.
pub struct Seed(String);

impl Seed {
    /// The seed text. Handle with care: it controls the account.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Seed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Seed(<hidden>)")
    }
}

/// An ed25519 Testnet account. Its keys are derived once, when it is made,
/// never per move. Never prints its seed or private key.
pub struct Account {
    wallet: Wallet,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Account({}, <keys hidden>)", self.wallet.classic_address)
    }
}

impl Account {
    /// The account for an ed25519 seed. secp256k1 seeds are refused.
    pub fn from_seed(seed: &str) -> Result<Self, LedgerError> {
        if !seed.starts_with("sEd") {
            return Err(LedgerError::NotEd25519);
        }
        // A fixed message: the library's error can carry bytes decoded from
        // the seed (Debug of its address codec's VecResizeError prints them).
        let wallet = Wallet::new(seed, 0)
            .map_err(|_| LedgerError::Build("the seed could not be decoded".into()))?;
        if !wallet.public_key.to_ascii_uppercase().starts_with("ED") {
            return Err(LedgerError::NotEd25519);
        }
        Ok(Account { wallet })
    }

    /// The classic address (`r...`).
    pub fn address(&self) -> &str {
        &self.wallet.classic_address
    }

    /// The public key, as hex (`ED...`).
    pub fn public_key(&self) -> &str {
        &self.wallet.public_key
    }
}

/// A newly funded Testnet account.
#[derive(Debug)]
pub struct Funded {
    /// The account, keys derived.
    pub account: Account,
    /// The seed, as the faucet issued it.
    pub seed: Seed,
}

/// The outcome of a submitted transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The transaction hash, computed before submission.
    pub hash: String,
    /// The result code from a validated ledger, or the preliminary one if
    /// the transaction never validated.
    pub result: String,
    /// Whether `result` comes from a validated ledger.
    pub validated: bool,
    /// The validated ledger that holds it.
    pub ledger_index: Option<u64>,
    /// The result the server gave on submission (not final).
    pub preliminary: String,
    /// The account sequence the transaction used. An escrow or offer is
    /// later named by it (`OfferSequence`).
    pub sequence: u32,
}

/// The hash of a signed transaction blob: SHA-512Half of `TXN\0` + blob.
pub fn transaction_hash(signed_blob: &[u8]) -> String {
    let mut data = vec![0x54, 0x58, 0x4E, 0x00];
    data.extend_from_slice(signed_blob);
    let digest = Sha512::digest(&data);
    crate::upper_hex(&digest[..32])
}

/// Decode hex, upper or lower case.
pub fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("odd length".into());
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| format!("bad hex at {i}")))
        .collect()
}

/// How long a transaction may wait to be included, in ledgers.
const EXPIRY_LEDGERS: u64 = 20;
/// The smallest fee sent, in drops.
const MIN_FEE_DROPS: u64 = 12;

/// Proof that a server reported the Testnet's network id.
///
/// A [`Testnet`] client can't be built without one, and the only way to get
/// one is [`Verified::check`], which runs [`require_testnet`]. Its field is
/// private to this module, so no other code, in this file or outside it, can
/// make one. A future constructor that skips the network check doesn't
/// compile.
mod verified {
    use crate::{NotTestnet, require_testnet};

    pub struct Verified(());

    impl Verified {
        /// The server's reported network id, checked.
        pub fn check(reported: Option<u32>) -> Result<Verified, NotTestnet> {
            require_testnet(reported).map(|()| Verified(()))
        }
    }
}

/// Verified public-Testnet amendment report returned by [`Testnet::verify_required_amendments`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestnetAmendmentReport {
    /// Required active amendments (`TESTNET_REQUIRED_AMENDMENTS`) confirmed `enabled: true`.
    pub verified_enabled: Vec<String>,
    /// Retired core-protocol features (`Checks`, `TicketBatch`, `Clawback`) observed with
    /// `enabled: false` (expected on `xrpld 3.5+` once retired into core protocol).
    pub retired_core_reported_false: Vec<String>,
    /// Full feature map (`name` -> `enabled`) observed from the `feature` RPC.
    pub all_features: BTreeMap<String, bool>,
}

/// Snapshot of validated ledger head, close-time fields, and `complete_ledgers` coverage.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedLedgerStatus {
    /// Latest validated ledger sequence reported by the node.
    pub validated_seq: u64,
    /// Validated ledger `close_time` in XRPL Ripple-epoch seconds (if reported).
    pub close_time_ripple: Option<u64>,
    /// Validated ledger `close_time_resolution` in seconds (if reported).
    pub close_time_resolution: Option<u32>,
    /// Validated ledger `close_flags` bitmask (`0x01` = `sLCF_NoConsensusTime`).
    pub close_flags: u32,
    /// Raw `complete_ledgers` string reported by `server_info` (e.g. `"16111-98793"`).
    pub complete_ledgers: String,
    /// Reported `reserve_base_xrp` from `server_info.validated_ledger` if present.
    pub reserve_base_xrp: Option<f64>,
    /// Reported `reserve_inc_xrp` from `server_info.validated_ledger` if present.
    pub reserve_inc_xrp: Option<f64>,
}

/// Parse an XRPL `server_info.complete_ledgers` range list (e.g. `"16111-98793"`,
/// `"7-100,101-200"`, `"42"`, `"empty"`) into sorted, merged inclusive `(start, end)` intervals.
#[must_use]
pub fn parse_complete_ledgers(spec: &str) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for raw_part in spec.split(',') {
        let part = raw_part.trim();
        if part.is_empty() || part.eq_ignore_ascii_case("empty") {
            continue;
        }
        let parsed = if let Some((lo_s, hi_s)) = part.split_once('-') {
            match (lo_s.trim().parse::<u64>(), hi_s.trim().parse::<u64>()) {
                (Ok(lo), Ok(hi)) if lo <= hi => Some((lo, hi)),
                _ => None,
            }
        } else {
            part.parse::<u64>().ok().map(|n| (n, n))
        };
        if let Some(pair) = parsed {
            ranges.push(pair);
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1)
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        merged.push((start, end));
    }
    merged
}

/// Return `true` iff `complete_ledgers` continuously covers every ledger in `[start..=end]`.
///
/// Used before declaring `tefMAX_LEDGER` finality so a pruned or gapped public RPC node
/// never tricks Steward into thinking an unfound transaction expired.
#[must_use]
pub fn complete_ledgers_covers(spec: &str, start: u64, end: u64) -> bool {
    if start > end {
        return false;
    }
    parse_complete_ledgers(spec)
        .into_iter()
        .any(|(lo, hi)| lo <= start && end <= hi)
}

/// The XRPL Testnet, through one or more failover JSON-RPC endpoints.
///
/// Every constructor checks the server's network id before it returns, and
/// each one has a test that network id 0 and a missing id are refused after
/// that single request (CLAUDE.md: a new constructor needs the same test).
/// Backup failover endpoints are also verified via `server_info` +
/// `require_testnet` before any non-`server_info` RPC is ever sent to them.
pub struct Testnet<T: Transport = Ureq> {
    transport: T,
    rpc_urls: Vec<String>,
    active_rpc: Cell<usize>,
    verified_endpoints: RefCell<Vec<bool>>,
    faucet_url: String,
    poll: Duration,
    max_polls: u32,
    _verified: verified::Verified,
}

impl Testnet<Ureq> {
    /// Connect to the primary public Testnet RPC endpoint, checking the network id first.
    pub fn connect() -> Result<Self, LedgerError> {
        Testnet::public_testnet_through(Ureq)
    }

    /// Connect to the public Testnet failover pool (`s.altnet` -> `clio.altnet` -> `testnet.xrpl-labs.com`),
    /// verifying `network_id == 1` before any other RPC is sent.
    pub fn connect_failover() -> Result<Self, LedgerError> {
        Testnet::public_testnet_failover_through(Ureq)
    }
}

/// Call a JSON-RPC method through `transport` and return its `result`.
fn rpc<T: Transport>(
    transport: &T,
    url: &str,
    method: &str,
    params: Json,
) -> Result<Json, LedgerError> {
    let body = json!({ "method": method, "params": [params] });
    let reply = transport.post(url, &body).map_err(LedgerError::Transport)?;
    let result = reply
        .get("result")
        .cloned()
        .ok_or_else(|| LedgerError::Reply(format!("{method}: no result")))?;
    if let Some(error) = result.get("error").and_then(|e| e.as_str()) {
        return Err(LedgerError::Rpc {
            method: method.to_string(),
            error: error.to_string(),
        });
    }
    Ok(result)
}

fn verify_endpoint_is_testnet<T: Transport>(
    transport: &T,
    url: &str,
) -> Result<verified::Verified, LedgerError> {
    let info = rpc(transport, url, "server_info", json!({}))?;
    let reported = info["info"]["network_id"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    verified::Verified::check(reported).map_err(LedgerError::NotTestnet)
}

fn is_failover_error(err: &LedgerError) -> bool {
    match err {
        LedgerError::Transport(_) => true,
        LedgerError::Rpc { error, .. } => matches!(
            error.as_str(),
            "tooBusy" | "slowDown" | "noCurrent" | "noNetwork" | "lgrNotFound"
        ),
        _ => false,
    }
}

impl<T: Transport> Testnet<T> {
    /// What [`Testnet::connect`] does, through any transport, so a test can
    /// check that path: the public Testnet's primary endpoint, network id checked.
    fn public_testnet_through(transport: T) -> Result<Self, LedgerError> {
        Testnet::with_transport(transport, TESTNET_JSON_RPC, TESTNET_FAUCET)
    }

    /// What [`Testnet::connect_failover`] does, through any transport, so a test can
    /// check that path: all public Testnet failover endpoints, network id checked.
    fn public_testnet_failover_through(transport: T) -> Result<Self, LedgerError> {
        let urls: Vec<String> = TESTNET_RPC_ENDPOINTS
            .iter()
            .map(|u| (*u).to_string())
            .collect();
        Testnet::with_failover_transport(transport, urls, TESTNET_FAUCET)
    }

    /// Connect through a given transport. The server must report network id
    /// 1, or nothing else is ever sent.
    pub fn with_transport(
        transport: T,
        rpc_url: &str,
        faucet_url: &str,
    ) -> Result<Self, LedgerError> {
        Testnet::with_failover_transport(transport, vec![rpc_url.to_string()], faucet_url)
    }

    /// Connect through a given transport with an ordered list of failover JSON-RPC endpoints.
    ///
    /// Endpoint 0 is verified immediately via `server_info` (`require_testnet`). Any server
    /// reporting a non-Testnet `network_id` (or none) fails closed immediately with
    /// [`LedgerError::NotTestnet`]. Backup endpoints are verified on demand before receiving
    /// any non-`server_info` RPC.
    pub fn with_failover_transport(
        transport: T,
        rpc_urls: Vec<String>,
        faucet_url: &str,
    ) -> Result<Self, LedgerError> {
        if rpc_urls.is_empty() {
            return Err(LedgerError::Reply(
                "Testnet failover client requires at least one RPC endpoint".into(),
            ));
        }
        let mut verified_flags = vec![false; rpc_urls.len()];
        let mut last_err: Option<LedgerError> = None;
        for (idx, url) in rpc_urls.iter().enumerate() {
            match verify_endpoint_is_testnet(&transport, url) {
                Ok(verified) => {
                    verified_flags[idx] = true;
                    return Ok(Testnet {
                        transport,
                        rpc_urls,
                        active_rpc: Cell::new(idx),
                        verified_endpoints: RefCell::new(verified_flags),
                        faucet_url: faucet_url.to_string(),
                        poll: Duration::from_secs(1),
                        max_polls: 60,
                        _verified: verified,
                    });
                }
                Err(LedgerError::NotTestnet(e)) => {
                    return Err(LedgerError::NotTestnet(e));
                }
                Err(err) if is_failover_error(&err) && idx + 1 < rpc_urls.len() => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| LedgerError::Transport("no reachable Testnet RPC".into())))
    }

    /// Configured JSON-RPC failover endpoints in priority order.
    #[must_use]
    pub fn rpc_urls(&self) -> &[String] {
        &self.rpc_urls
    }

    /// Currently active JSON-RPC endpoint URL.
    #[must_use]
    pub fn active_rpc_url(&self) -> &str {
        &self.rpc_urls[self.active_rpc.get()]
    }

    /// How often, and how many times, [`submit`](Self::submit) checks for a
    /// validated result.
    pub fn with_polling(mut self, every: Duration, times: u32) -> Self {
        self.poll = every;
        self.max_polls = times;
        self
    }

    fn ensure_endpoint_verified(&self, idx: usize) -> Result<(), LedgerError> {
        if self.verified_endpoints.borrow()[idx] {
            return Ok(());
        }
        let _ = verify_endpoint_is_testnet(&self.transport, &self.rpc_urls[idx])?;
        self.verified_endpoints.borrow_mut()[idx] = true;
        Ok(())
    }

    /// Call a JSON-RPC method and return its `result`, failing over to backup verified
    /// Testnet endpoints on transport errors or transient server-load RPC errors.
    pub fn call(&self, method: &str, params: Json) -> Result<Json, LedgerError> {
        let count = self.rpc_urls.len();
        let start = self.active_rpc.get();
        let mut last_err: Option<LedgerError> = None;

        for offset in 0..count {
            let idx = (start + offset) % count;
            if let Err(err) = self.ensure_endpoint_verified(idx) {
                match err {
                    LedgerError::NotTestnet(e) => return Err(LedgerError::NotTestnet(e)),
                    other if is_failover_error(&other) && offset + 1 < count => {
                        last_err = Some(other);
                        continue;
                    }
                    other => return Err(other),
                }
            }
            match rpc(&self.transport, &self.rpc_urls[idx], method, params.clone()) {
                Ok(result) => {
                    self.active_rpc.set(idx);
                    return Ok(result);
                }
                Err(err) if is_failover_error(&err) && offset + 1 < count => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err
            .unwrap_or_else(|| LedgerError::Transport("all Testnet RPC endpoints failed".into())))
    }

    /// Look up transaction `tx_hash`, checking the active endpoint first and falling through
    /// to backup archival endpoints (such as Clio) when a pruned node reports `txnNotFound`
    /// or `lgrNotFound`.
    pub fn lookup_tx_across_endpoints(&self, tx_hash: &str) -> Result<Json, LedgerError> {
        let count = self.rpc_urls.len();
        let start = self.active_rpc.get();
        let params = json!({ "transaction": tx_hash });
        let mut last_err: Option<LedgerError> = None;

        for offset in 0..count {
            let idx = (start + offset) % count;
            if let Err(err) = self.ensure_endpoint_verified(idx) {
                match err {
                    LedgerError::NotTestnet(e) => return Err(LedgerError::NotTestnet(e)),
                    other if offset + 1 < count => {
                        last_err = Some(other);
                        continue;
                    }
                    other => return Err(other),
                }
            }
            match rpc(&self.transport, &self.rpc_urls[idx], "tx", params.clone()) {
                Ok(result) => return Ok(result),
                Err(LedgerError::Rpc { ref error, .. })
                    if (error == "txnNotFound" || error == "lgrNotFound") && offset + 1 < count =>
                {
                    last_err = Some(LedgerError::Rpc {
                        method: "tx".to_string(),
                        error: error.clone(),
                    });
                }
                Err(err) if is_failover_error(&err) && offset + 1 < count => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| LedgerError::Rpc {
            method: "tx".to_string(),
            error: "txnNotFound".to_string(),
        }))
    }

    /// Verify on boot that all 8 active public-Testnet amendments (`TESTNET_REQUIRED_AMENDMENTS`)
    /// are reported `enabled: true` by the `feature` RPC.
    ///
    /// Retired core-protocol features (`Checks`, `TicketBatch`, `Clawback`) report
    /// `enabled: false` on `xrpld 3.5+` and are intentionally NOT required to report `true`.
    pub fn verify_required_amendments(&self) -> Result<TestnetAmendmentReport, LedgerError> {
        let res = self.call("feature", json!({}))?;
        let Some(map) = res
            .get("features")
            .and_then(Json::as_object)
            .or_else(|| res.as_object())
        else {
            return Err(LedgerError::Reply(
                "feature response did not contain a JSON feature map".into(),
            ));
        };

        let mut by_name: BTreeMap<String, bool> = BTreeMap::new();
        for (key, entry) in map {
            if key == "status" || !entry.is_object() {
                continue;
            }
            let enabled = entry
                .get("enabled")
                .and_then(Json::as_bool)
                .unwrap_or(false);
            if let Some(name) = entry.get("name").and_then(Json::as_str) {
                by_name.insert(name.to_string(), enabled);
            } else {
                by_name.insert(key.clone(), enabled);
            }
        }

        let mut verified_enabled = Vec::with_capacity(TESTNET_REQUIRED_AMENDMENTS.len());
        let mut missing_or_disabled = Vec::new();
        for name in TESTNET_REQUIRED_AMENDMENTS {
            if by_name.get(*name).copied() == Some(true) {
                verified_enabled.push((*name).to_string());
            } else {
                missing_or_disabled.push((*name).to_string());
            }
        }
        if !missing_or_disabled.is_empty() {
            return Err(LedgerError::Reply(format!(
                "required Testnet amendments not enabled: {}",
                missing_or_disabled.join(", ")
            )));
        }

        let mut retired_core_reported_false = Vec::new();
        for retired in TESTNET_RETIRED_CORE_FEATURES {
            if by_name.get(*retired).copied() == Some(false) {
                retired_core_reported_false.push((*retired).to_string());
            }
        }

        Ok(TestnetAmendmentReport {
            verified_enabled,
            retired_core_reported_false,
            all_features: by_name,
        })
    }

    /// Query `server_info` and validated `ledger` header to inspect the validated head,
    /// close-time resolution/flags, reserves, and `complete_ledgers` history range.
    pub fn validated_ledger_status(&self) -> Result<ValidatedLedgerStatus, LedgerError> {
        let info_reply = self.call("server_info", json!({}))?;
        let info = info_reply
            .get("info")
            .ok_or_else(|| LedgerError::Reply("server_info: missing info object".into()))?;
        let complete_ledgers = info
            .get("complete_ledgers")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        let vl = info.get("validated_ledger");
        let seq_from_info = vl.and_then(|v| v.get("seq")).and_then(Json::as_u64);
        let reserve_base_xrp = vl
            .and_then(|v| v.get("reserve_base_xrp"))
            .and_then(Json::as_f64);
        let reserve_inc_xrp = vl
            .and_then(|v| v.get("reserve_inc_xrp"))
            .and_then(Json::as_f64);

        let ledger_reply = self.call(
            "ledger",
            json!({
                "ledger_index": "validated",
                "transactions": false,
                "expand": false
            }),
        )?;
        let ledger = ledger_reply.get("ledger");
        let validated_seq = ledger
            .and_then(|l| {
                l.get("ledger_index").and_then(Json::as_u64).or_else(|| {
                    l.get("ledger_index")
                        .and_then(Json::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                })
            })
            .or_else(|| ledger_reply.get("ledger_index").and_then(Json::as_u64))
            .or(seq_from_info)
            .ok_or_else(|| LedgerError::Reply("validated_ledger_status: missing seq".into()))?;
        let close_time_ripple = ledger
            .and_then(|l| l.get("close_time"))
            .and_then(Json::as_u64);
        let close_time_resolution = ledger
            .and_then(|l| l.get("close_time_resolution"))
            .and_then(Json::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let close_flags = ledger
            .and_then(|l| l.get("close_flags"))
            .and_then(Json::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);

        Ok(ValidatedLedgerStatus {
            validated_seq,
            close_time_ripple,
            close_time_resolution,
            close_flags,
            complete_ledgers,
            reserve_base_xrp,
            reserve_inc_xrp,
        })
    }

    /// Fund a new account from the Testnet faucet: one call. The seed must
    /// be ed25519 and derive to the address the faucet reports.
    pub fn fund_new_account(&self) -> Result<Funded, LedgerError> {
        let reply = self
            .transport
            .post(&self.faucet_url, &json!({ "userAgent": "merchant-league" }))
            .map_err(LedgerError::Transport)?;
        let seed = reply["seed"]
            .as_str()
            .or_else(|| reply["account"]["secret"].as_str())
            .ok_or_else(|| LedgerError::Reply("faucet: no seed".into()))?;
        let reported = reply["account"]["classicAddress"]
            .as_str()
            .or_else(|| reply["account"]["address"].as_str())
            .ok_or_else(|| LedgerError::Reply("faucet: no address".into()))?;
        let account = Account::from_seed(seed)?;
        if account.address() != reported {
            return Err(LedgerError::Reply(format!(
                "faucet: the seed derives to {}, not the reported {reported}",
                account.address()
            )));
        }
        Ok(Funded {
            account,
            seed: Seed(seed.to_string()),
        })
    }

    /// Wait until `address` exists in a validated ledger.
    pub fn wait_for_account(&self, address: &str) -> Result<(), LedgerError> {
        for _ in 0..self.max_polls {
            match self.call(
                "account_info",
                json!({ "account": address, "ledger_index": "validated" }),
            ) {
                Ok(_) => return Ok(()),
                Err(LedgerError::Rpc { error, .. }) if error == "actNotFound" => {
                    std::thread::sleep(self.poll)
                }
                Err(e) => return Err(e),
            }
        }
        Err(LedgerError::Reply(format!("{address} did not appear")))
    }

    /// Fill in, sign, hash, submit and wait for `tx` from `account`.
    ///
    /// `Sequence`, `LastLedgerSequence` and (if not set) `Fee` are filled in
    /// here; xrpl-rust's `sign` sets `SigningPubKey` and `TxnSignature`. A
    /// result that never validates comes back with `validated: false`.
    pub fn submit<'a, Tx, F>(&self, account: &Account, tx: &mut Tx) -> Result<Receipt, LedgerError>
    where
        F: IntoEnumIterator + Serialize + fmt::Debug + PartialEq,
        Tx: Transaction<'a, F> + Model + Serialize + DeserializeOwned + Clone + fmt::Debug,
    {
        let info = self.call(
            "account_info",
            json!({ "account": account.address(), "ledger_index": "current" }),
        )?;
        let sequence = info["account_data"]["Sequence"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| LedgerError::Reply("account_info: no Sequence".into()))?;
        let current = self.call("ledger_current", json!({}))?["ledger_current_index"]
            .as_u64()
            .ok_or_else(|| LedgerError::Reply("ledger_current: no index".into()))?;
        let last = current
            .checked_add(EXPIRY_LEDGERS)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| LedgerError::Reply("ledger index too large".into()))?;
        let fee_needed = tx.get_common_fields().fee.is_none();
        let fee = if fee_needed {
            let reply = self.call("fee", json!({}))?;
            let open = reply["drops"]["open_ledger_fee"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(MIN_FEE_DROPS);
            Some(open.max(MIN_FEE_DROPS))
        } else {
            None
        };
        {
            let common = tx.get_mut_common_fields();
            common.sequence = Some(sequence);
            common.last_ledger_sequence = Some(last);
            if let Some(drops) = fee {
                common.fee = Some(XRPAmount::from(drops.to_string()));
            }
        }
        xrpl::signing::sign(tx, &account.wallet, false)
            .map_err(|e| LedgerError::Build(format!("signing failed: {e}")))?;
        let blob = encode(tx).map_err(|e| LedgerError::Build(format!("encoding failed: {e}")))?;
        let hash = transaction_hash(&decode_hex(&blob).map_err(LedgerError::Build)?);

        let submitted = self.call("submit", json!({ "tx_blob": blob }))?;
        let preliminary = submitted["engine_result"]
            .as_str()
            .unwrap_or_default()
            .to_string();

        let mut saw_txn_not_found = false;
        for _ in 0..self.max_polls {
            match self.call("tx", json!({ "transaction": hash })) {
                Ok(found) if found["validated"] == true => {
                    return validated_receipt_from_tx(&found, hash, preliminary, sequence);
                }
                Ok(_) => {
                    saw_txn_not_found = false;
                }
                Err(LedgerError::Rpc { error, .. }) if error == "txnNotFound" => {
                    saw_txn_not_found = true;
                }
                Err(e) => return Err(e),
            }
            let now = self.call("ledger_current", json!({}))?["ledger_current_index"]
                .as_u64()
                .unwrap_or(0);
            if now > u64::from(last) + 1 {
                break;
            }
            std::thread::sleep(self.poll);
        }
        if saw_txn_not_found && self.rpc_urls.len() > 1 {
            match self.lookup_tx_across_endpoints(&hash) {
                Ok(found) if found["validated"] == true => {
                    return validated_receipt_from_tx(&found, hash, preliminary, sequence);
                }
                Ok(_) => {}
                Err(LedgerError::Rpc { error, .. })
                    if error == "txnNotFound" || error == "lgrNotFound" => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Receipt {
            hash,
            result: preliminary.clone(),
            validated: false,
            ledger_index: None,
            preliminary,
            sequence,
        })
    }
}

fn validated_receipt_from_tx(
    found: &Json,
    hash: String,
    preliminary: String,
    sequence: u32,
) -> Result<Receipt, LedgerError> {
    let result = found["meta"]["TransactionResult"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            LedgerError::Reply(format!(
                "validated tx {hash} missing meta.TransactionResult"
            ))
        })?
        .to_string();
    Ok(Receipt {
        hash,
        result,
        validated: true,
        ledger_index: found["ledger_index"].as_u64(),
        preliminary,
        sequence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use xrpl::models::transactions::account_set::{AccountSet, AccountSetFlag};

    /// A fixed ed25519 seed, for offline tests only.
    fn test_seed() -> String {
        // Generated once by xrpl-rust's own seed generator.
        Wallet::create(Some(xrpl::constants::CryptoAlgorithm::ED25519))
            .map(|w| w.seed.clone())
            .unwrap_or_default()
    }

    /// A scripted transport: each method gets its next queued reply.
    struct Fake {
        replies: RefCell<Vec<(String, VecDeque<Json>)>>,
        sent: RefCell<Vec<Json>>,
        urls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                replies: RefCell::new(Vec::new()),
                sent: RefCell::new(Vec::new()),
                urls: RefCell::new(Vec::new()),
            }
        }

        fn on(self, key: &str, reply: Json) -> Self {
            {
                let mut all = self.replies.borrow_mut();
                match all.iter_mut().find(|(k, _)| k == key) {
                    Some((_, q)) => q.push_back(reply),
                    None => all.push((key.to_string(), VecDeque::from([reply]))),
                }
            }
            self
        }
    }

    impl Transport for Fake {
        fn post(&self, url: &str, body: &Json) -> Result<Json, String> {
            self.sent.borrow_mut().push(body.clone());
            self.urls.borrow_mut().push(url.to_string());
            let key = body["method"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| url.to_string());
            let mut all = self.replies.borrow_mut();
            let queue = all
                .iter_mut()
                .find(|(k, _)| *k == key)
                .map(|(_, q)| q)
                .ok_or_else(|| format!("no reply scripted for {key}"))?;
            if queue.len() > 1 {
                queue.pop_front().ok_or_else(|| "empty".to_string())
            } else {
                queue.front().cloned().ok_or_else(|| "empty".to_string())
            }
        }
    }

    fn ok(result: Json) -> Json {
        json!({ "result": result })
    }

    fn testnet_info() -> Json {
        ok(json!({ "info": { "network_id": 1 } }))
    }

    fn connect(fake: Fake) -> Result<Testnet<Fake>, LedgerError> {
        Ok(Testnet::with_transport(fake, "rpc", "faucet")?.with_polling(Duration::ZERO, 5))
    }

    fn account_set(account: &Account) -> AccountSet<'static> {
        AccountSet::new(
            account.address().to_string().into(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(AccountSetFlag::AsfDefaultRipple),
            None,
            None,
            None,
        )
    }

    /// Lends a `Fake` to a client, so the test can read what was sent after
    /// the client is gone.
    struct Lent<'a>(&'a Fake);

    impl Transport for Lent<'_> {
        fn post(&self, url: &str, body: &Json) -> Result<Json, String> {
            self.0.post(url, body)
        }
    }

    /// Every public way to build a ledger client. A new constructor gets a
    /// line here, so the test below covers it (CLAUDE.md).
    #[derive(Debug, Clone, Copy)]
    enum Constructor {
        /// `Testnet::with_transport`.
        WithTransport,
        /// `Testnet::connect`: this is its path, with `Ureq` swapped for the
        /// fake transport. It must go to the public Testnet's endpoint.
        Connect,
        /// `Testnet::with_failover_transport`.
        WithFailoverTransport,
        /// `Testnet::connect_failover`: verifies the public Testnet failover pool.
        ConnectFailover,
    }

    const CONSTRUCTORS: [Constructor; 4] = [
        Constructor::WithTransport,
        Constructor::Connect,
        Constructor::WithFailoverTransport,
        Constructor::ConnectFailover,
    ];

    fn build(how: Constructor, fake: &Fake) -> Result<Testnet<Lent<'_>>, LedgerError> {
        match how {
            Constructor::WithTransport => Testnet::with_transport(Lent(fake), "rpc", "faucet"),
            Constructor::Connect => Testnet::public_testnet_through(Lent(fake)),
            Constructor::WithFailoverTransport => Testnet::with_failover_transport(
                Lent(fake),
                vec!["rpc-primary".into(), "rpc-clio".into()],
                "faucet",
            ),
            Constructor::ConnectFailover => Testnet::public_testnet_failover_through(Lent(fake)),
        }
    }

    #[test]
    fn every_constructor_refuses_a_server_that_is_not_the_testnet_after_one_request() {
        let refused = [
            (json!({ "network_id": 0 }), Some(0)),
            (json!({ "network_id": 2 }), Some(2)),
            (json!({ "network_id": u32::MAX }), Some(u32::MAX)),
            (json!({}), None),
        ];
        for how in CONSTRUCTORS {
            for (info, reported) in refused.clone() {
                let fake = Fake::new().on("server_info", ok(json!({ "info": info })));
                let result = build(how, &fake);
                assert!(
                    matches!(
                        result,
                        Err(LedgerError::NotTestnet(NotTestnet { reported: r })) if r == reported
                    ),
                    "{how:?} {reported:?}"
                );
                // Only server_info was ever sent. No client exists, so no
                // submit or faucet call can follow: no second request reaches
                // a server that isn't the Testnet.
                let sent = fake.sent.borrow();
                assert_eq!(sent.len(), 1, "{how:?} {reported:?}");
                assert_eq!(sent[0]["method"], "server_info");
            }
            // The Testnet itself is accepted, after the same single request.
            let fake = Fake::new().on("server_info", testnet_info());
            assert!(build(how, &fake).is_ok(), "{how:?}");
            assert_eq!(fake.sent.borrow().len(), 1);
        }
    }

    #[test]
    fn connect_asks_the_public_testnet_endpoint() {
        let fake = Fake::new().on("server_info", testnet_info());
        assert!(build(Constructor::Connect, &fake).is_ok());
        assert_eq!(fake.urls.borrow().as_slice(), [TESTNET_JSON_RPC]);
    }

    #[test]
    fn rpc_errors_and_bad_replies_are_reported() -> Result<(), LedgerError> {
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on("ledger_current", ok(json!({ "error": "noNetwork" })))
            .on("fee", json!({ "nothing": true }));
        let net = connect(fake)?;
        assert_eq!(
            net.call("ledger_current", json!({})),
            Err(LedgerError::Rpc {
                method: "ledger_current".into(),
                error: "noNetwork".into()
            })
        );
        assert!(matches!(
            net.call("fee", json!({})),
            Err(LedgerError::Reply(_))
        ));
        assert!(matches!(
            net.call("unscripted", json!({})),
            Err(LedgerError::Transport(_))
        ));
        Ok(())
    }

    fn submit_script(tx_reply: Json) -> Fake {
        Fake::new()
            .on("server_info", testnet_info())
            .on(
                "account_info",
                ok(json!({ "account_data": { "Sequence": 7 } })),
            )
            .on("ledger_current", ok(json!({ "ledger_current_index": 100 })))
            .on("fee", ok(json!({ "drops": { "open_ledger_fee": "10" } })))
            .on("submit", ok(json!({ "engine_result": "tesSUCCESS" })))
            .on("tx", tx_reply)
    }

    #[test]
    fn a_submit_signs_hashes_locally_and_returns_the_validated_result() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let net = connect(submit_script(ok(json!({
            "validated": true,
            "ledger_index": 101,
            "meta": { "TransactionResult": "tesSUCCESS" }
        }))))?;
        let receipt = net.submit(&account, &mut account_set(&account))?;
        assert!(receipt.validated);
        assert_eq!(receipt.result, "tesSUCCESS");
        assert_eq!(receipt.ledger_index, Some(101));
        assert_eq!(receipt.sequence, 7);
        let sent = net.transport.sent.borrow();
        let blob = sent
            .iter()
            .find(|b| b["method"] == "submit")
            .and_then(|b| b["params"][0]["tx_blob"].as_str().map(str::to_string))
            .unwrap_or_default();
        // The hash looked up is the hash of the blob that was submitted.
        let expected = transaction_hash(&decode_hex(&blob).map_err(LedgerError::Build)?);
        assert_eq!(receipt.hash, expected);
        let looked_up = sent
            .iter()
            .find(|b| b["method"] == "tx")
            .map(|b| b["params"][0]["transaction"].clone());
        assert_eq!(looked_up, Some(json!(expected)));
        // Fee 12 drops (never below the minimum), sequence 7, expiry 120.
        assert!(blob.contains("68400000000000000C"), "{blob}");
        assert!(blob.contains("2400000007"), "{blob}");
        assert!(blob.contains("201B00000078"), "{blob}");
        Ok(())
    }

    #[test]
    fn a_failed_result_keeps_its_hash() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let net = connect(submit_script(ok(json!({
            "validated": true,
            "ledger_index": 102,
            "meta": { "TransactionResult": "tecNO_PERMISSION" }
        }))))?;
        let receipt = net.submit(&account, &mut account_set(&account))?;
        assert_eq!(receipt.result, "tecNO_PERMISSION");
        assert!(receipt.validated);
        assert_eq!(receipt.hash.len(), 64);
        Ok(())
    }

    #[test]
    fn a_set_fee_is_kept_and_a_transaction_that_never_validates_says_so() -> Result<(), LedgerError>
    {
        let account = Account::from_seed(&test_seed())?;
        let fake = submit_script(ok(json!({ "error": "txnNotFound" })))
            .on("ledger_current", ok(json!({ "ledger_current_index": 100 })))
            .on("ledger_current", ok(json!({ "ledger_current_index": 200 })));
        let net = connect(fake)?;
        let mut tx = account_set(&account);
        tx.common_fields.fee = Some(XRPAmount::from("15"));
        let receipt = net.submit(&account, &mut tx)?;
        assert!(!receipt.validated);
        assert_eq!(receipt.ledger_index, None);
        let sent = net.transport.sent.borrow();
        assert!(!sent.iter().any(|b| b["method"] == "fee"));
        Ok(())
    }

    #[test]
    fn polling_gives_up_and_other_lookup_errors_are_returned() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let net = connect(submit_script(ok(json!({ "validated": false }))))?;
        assert!(!net.submit(&account, &mut account_set(&account))?.validated);
        let net = connect(submit_script(ok(json!({ "error": "tooBusy" }))))?;
        assert!(matches!(
            net.submit(&account, &mut account_set(&account)),
            Err(LedgerError::Rpc { .. })
        ));
        Ok(())
    }

    #[test]
    fn a_submit_without_a_sequence_or_ledger_is_refused() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on("account_info", ok(json!({ "account_data": {} })));
        assert!(matches!(
            connect(fake)?.submit(&account, &mut account_set(&account)),
            Err(LedgerError::Reply(_))
        ));
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on(
                "account_info",
                ok(json!({ "account_data": { "Sequence": 1 } })),
            )
            .on("ledger_current", ok(json!({})));
        assert!(matches!(
            connect(fake)?.submit(&account, &mut account_set(&account)),
            Err(LedgerError::Reply(_))
        ));
        Ok(())
    }

    #[test]
    fn a_submit_rejects_ledger_current_overflow_without_panicking() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        for current_index in [u64::MAX, u64::from(u32::MAX)] {
            let fake = Fake::new()
                .on("server_info", testnet_info())
                .on(
                    "account_info",
                    ok(json!({ "account_data": { "Sequence": 1 } })),
                )
                .on(
                    "ledger_current",
                    ok(json!({ "ledger_current_index": current_index })),
                );
            assert!(matches!(
                connect(fake)?.submit(&account, &mut account_set(&account)),
                Err(LedgerError::Reply(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn validated_tx_without_transaction_result_is_rejected() -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let net = connect(submit_script(ok(json!({
            "validated": true,
            "ledger_index": 102,
            "meta": {}
        }))))?;
        let err = match net.submit(&account, &mut account_set(&account)) {
            Err(err) => err,
            Ok(receipt) => panic!("missing meta.TransactionResult must error, got {receipt:?}"),
        };
        assert!(matches!(err, LedgerError::Reply(msg) if msg.contains("TransactionResult")));
        Ok(())
    }

    #[test]
    fn the_faucet_seed_must_be_ed25519_and_derive_to_the_reported_address()
    -> Result<(), LedgerError> {
        let seed = test_seed();
        let address = Account::from_seed(&seed)?.address().to_string();
        let fake = Fake::new().on("server_info", testnet_info()).on(
            "faucet",
            json!({ "seed": seed, "account": { "classicAddress": address } }),
        );
        let funded = connect(fake)?.fund_new_account()?;
        assert_eq!(funded.account.address(), address);
        assert_eq!(funded.seed.expose(), seed);
        assert!(!format!("{funded:?}").contains(&seed));

        let fake = Fake::new().on("server_info", testnet_info()).on(
            "faucet",
            json!({ "account": { "secret": seed, "address": "rrrrrrrrrrrrrrrrrrrrrhoLvTp" } }),
        );
        assert!(matches!(
            connect(fake)?.fund_new_account(),
            Err(LedgerError::Reply(_))
        ));
        for reply in [json!({}), json!({ "seed": seed })] {
            let fake = Fake::new()
                .on("server_info", testnet_info())
                .on("faucet", reply);
            assert!(matches!(
                connect(fake)?.fund_new_account(),
                Err(LedgerError::Reply(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn secp256k1_and_bad_seeds_are_refused() {
        let secp = Wallet::create(Some(xrpl::constants::CryptoAlgorithm::SECP256K1))
            .map(|w| w.seed.clone())
            .unwrap_or_default();
        assert!(matches!(
            Account::from_seed(&secp),
            Err(LedgerError::NotEd25519)
        ));
        assert!(matches!(
            Account::from_seed("sEdnotarealseed"),
            Err(LedgerError::Build(_))
        ));
        // A seed that fails to decode says so in fixed words, whatever the
        // library's error held. The second string came from 16 bytes of fresh
        // random entropy (2026-11-14), encoded as an ed25519 seed with its last
        // character then changed to break the checksum. The valid seed was
        // never printed, stored or funded, so this string is one character
        // from nothing anyone holds.
        for bad in ["sEdnotarealseed", "sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ"] {
            assert_eq!(
                Account::from_seed(bad).err(),
                Some(LedgerError::Build("the seed could not be decoded".into()))
            );
        }
    }

    #[test]
    fn an_account_never_prints_its_keys() -> Result<(), LedgerError> {
        let seed = test_seed();
        let account = Account::from_seed(&seed)?;
        let shown = format!("{account:?}");
        assert!(shown.contains(account.address()));
        assert!(!shown.contains(&seed));
        assert!(account.public_key().starts_with("ED"));
        Ok(())
    }

    #[test]
    fn waiting_for_an_account_retries_until_it_appears() -> Result<(), LedgerError> {
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on("account_info", ok(json!({ "error": "actNotFound" })))
            .on("account_info", ok(json!({ "account_data": {} })));
        assert_eq!(connect(fake)?.wait_for_account("r"), Ok(()));
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on("account_info", ok(json!({ "error": "actNotFound" })));
        assert!(matches!(
            connect(fake)?.wait_for_account("r"),
            Err(LedgerError::Reply(_))
        ));
        let fake = Fake::new()
            .on("server_info", testnet_info())
            .on("account_info", ok(json!({ "error": "tooBusy" })));
        assert!(matches!(
            connect(fake)?.wait_for_account("r"),
            Err(LedgerError::Rpc { .. })
        ));
        Ok(())
    }

    #[test]
    fn hex_and_errors() {
        assert_eq!(decode_hex("00ff10").ok(), Some(vec![0, 255, 16]));
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
        let all = [
            LedgerError::NotTestnet(NotTestnet { reported: Some(2) }),
            LedgerError::Transport("down".into()),
            LedgerError::Rpc {
                method: "m".into(),
                error: "e".into(),
            },
            LedgerError::Reply("r".into()),
            LedgerError::Build("b".into()),
            LedgerError::NotEd25519,
        ];
        for e in all {
            assert!(!e.to_string().is_empty());
        }
        assert_eq!(format!("{:?}", Seed("s".into())), "Seed(<hidden>)");
    }

    #[test]
    fn ledger_error_structured_shape_and_secret_scrubbing() {
        use crate::ToStructuredError as _;

        let ed_seed = "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r";
        let secp_seed = "sp5fghtJtpUorTwvof1NpDXAzNwf5";
        let cases = [
            (
                LedgerError::NotTestnet(NotTestnet { reported: Some(0) }),
                "NOT_TESTNET",
                false,
                false,
            ),
            (
                LedgerError::Transport(format!("Bearer tok_abc {ed_seed} down")),
                "LEDGER_TRANSPORT",
                true,
                true,
            ),
            (
                LedgerError::Rpc {
                    method: "account_info".into(),
                    error: "tooBusy".into(),
                },
                "LEDGER_RPC",
                true,
                true,
            ),
            (
                LedgerError::Rpc {
                    method: "account_info".into(),
                    error: "actNotFound".into(),
                },
                "LEDGER_RPC",
                true,
                false,
            ),
            (
                LedgerError::Reply(format!("OPENROUTER_API_KEY=sk-or-secret123 {secp_seed}")),
                "LEDGER_BAD_REPLY",
                true,
                false,
            ),
            (
                LedgerError::Build(format!("bad tx {ed_seed}")),
                "LEDGER_TX_BUILD",
                true,
                false,
            ),
            (LedgerError::NotEd25519, "NOT_ED25519_SEED", false, false),
        ];

        for (err, expected_code, expect_cause, expect_retryable) in cases {
            assert_eq!(err.code(), expected_code);
            let se = err.to_structured_error();
            assert_eq!(se.code, expected_code);
            assert!(!se.hint.is_empty());
            assert_eq!(se.cause.is_some(), expect_cause);
            assert_eq!(se.retryable, expect_retryable);
            let json = se
                .to_json_string()
                .unwrap_or_else(|e| panic!("json serialize: {e}"));
            let formatted = se.format_text();
            for text in [&json, &formatted, &se.message] {
                assert!(!text.contains(ed_seed), "leaked ed25519 seed: {text}");
                assert!(!text.contains(secp_seed), "leaked secp seed: {text}");
                assert!(!text.contains("tok_abc"), "leaked bearer token: {text}");
                assert!(!text.contains("sk-or-secret123"), "leaked api key: {text}");
            }
        }

        let no_dup_cases = [
            (
                LedgerError::Transport("connection reset by peer".into()),
                "connection reset by peer",
            ),
            (
                LedgerError::Rpc {
                    method: "server_info".into(),
                    error: "tooBusy".into(),
                },
                "tooBusy",
            ),
            (
                LedgerError::Reply("missing result.info".into()),
                "missing result.info",
            ),
            (
                LedgerError::Build("malformed destination".into()),
                "malformed destination",
            ),
        ];
        for (err, sentinel) in no_dup_cases {
            let se = err.to_structured_error();
            assert_eq!(se.cause.as_deref(), Some(sentinel));
            assert!(
                !se.message.contains(sentinel),
                "message duplicated cause `{sentinel}`: {}",
                se.message
            );
            assert_eq!(
                se.format_text().matches(sentinel).count(),
                1,
                "formatted error repeated cause `{sentinel}`: {}",
                se.format_text()
            );
        }
    }

    type RpcHandler = Box<dyn FnMut(&str, &str, &Json) -> Result<Json, String>>;

    /// URL-aware scripted transport for multi-RPC failover and archival Clio tests.
    struct UrlFake {
        handler: RefCell<RpcHandler>,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl UrlFake {
        fn new<F>(f: F) -> Self
        where
            F: FnMut(&str, &str, &Json) -> Result<Json, String> + 'static,
        {
            Self {
                handler: RefCell::new(Box::new(f)),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl Transport for UrlFake {
        fn post(&self, url: &str, body: &Json) -> Result<Json, String> {
            let method = body["method"].as_str().unwrap_or_default().to_string();
            self.calls
                .borrow_mut()
                .push((url.to_string(), method.clone()));
            (self.handler.borrow_mut())(url, &method, &body["params"][0])
        }
    }

    #[test]
    fn complete_ledgers_parser_merges_ranges_and_detects_pruned_gaps() {
        assert_eq!(parse_complete_ledgers(""), Vec::<(u64, u64)>::new());
        assert_eq!(parse_complete_ledgers("empty"), Vec::<(u64, u64)>::new());
        assert_eq!(
            parse_complete_ledgers("16111-98793"),
            vec![(16_111, 98_793)]
        );
        assert_eq!(
            parse_complete_ledgers(" 105-200 , 7-100 , 101-104 , 42 , bad-range , 99-50 "),
            vec![(7, 200)]
        );
        assert_eq!(
            parse_complete_ledgers("7-100,102-200"),
            vec![(7, 100), (102, 200)]
        );
        assert!(complete_ledgers_covers("16111-98793", 16_111, 16_117));
        assert!(!complete_ledgers_covers("16111-98793", 16_110, 16_116));
        assert!(!complete_ledgers_covers("7-100,102-200", 98, 104));
        assert!(complete_ledgers_covers("7-100,101-200", 98, 104));
        assert!(!complete_ledgers_covers("7-200", 50, 40));
    }

    #[test]
    fn failover_constructor_and_call_rotate_only_across_verified_testnet_nodes()
    -> Result<(), LedgerError> {
        // Empty RPC list is refused.
        assert!(matches!(
            Testnet::with_failover_transport(Fake::new(), Vec::new(), "faucet"),
            Err(LedgerError::Reply(_))
        ));

        // Primary transport failure falls over to secondary during boot.
        let boot_failover = UrlFake::new(|url, method, _| match (url, method) {
            ("https://primary", "server_info") => Err("connection refused".into()),
            ("https://clio", "server_info") => Ok(testnet_info()),
            ("https://clio", "fee") => Ok(ok(json!({ "drops": { "base_fee": "10" } }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net = Testnet::with_failover_transport(
            boot_failover,
            vec!["https://primary".into(), "https://clio".into()],
            "faucet",
        )?;
        assert_eq!(net.active_rpc_url(), "https://clio");
        assert_eq!(net.rpc_urls().len(), 2);
        assert_eq!(net.call("fee", json!({}))?["drops"]["base_fee"], "10");

        // Primary succeeds at boot, later returns tooBusy -> fails over to Clio after verifying Clio's network_id.
        let runtime_failover = UrlFake::new(|url, method, _| match (url, method) {
            ("https://primary", "server_info") => Ok(testnet_info()),
            ("https://primary", "ledger_current") => Ok(ok(json!({ "error": "tooBusy" }))),
            ("https://clio", "server_info") => Ok(testnet_info()),
            ("https://clio", "ledger_current") => Ok(ok(json!({ "ledger_current_index": 500 }))),
            ("https://clio", "tx") => Ok(ok(json!({
                "validated": true,
                "ledger_index": 450,
                "meta": { "TransactionResult": "tesSUCCESS" }
            }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net2 = Testnet::with_failover_transport(
            runtime_failover,
            vec!["https://primary".into(), "https://clio".into()],
            "faucet",
        )?;
        assert_eq!(net2.active_rpc_url(), "https://primary");
        let cur = net2.call("ledger_current", json!({}))?;
        assert_eq!(cur["ledger_current_index"], 500);
        assert_eq!(net2.active_rpc_url(), "https://clio");

        // Backup reporting non-Testnet network_id fails closed immediately with NotTestnet.
        let bad_backup = UrlFake::new(|url, method, _| match (url, method) {
            ("https://primary", "server_info") => Ok(testnet_info()),
            ("https://primary", "fee") => Err("timeout".into()),
            ("https://rogue", "server_info") => Ok(ok(json!({ "info": { "network_id": 0 } }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net3 = Testnet::with_failover_transport(
            bad_backup,
            vec!["https://primary".into(), "https://rogue".into()],
            "faucet",
        )?;
        assert!(matches!(
            net3.call("fee", json!({})),
            Err(LedgerError::NotTestnet(NotTestnet { reported: Some(0) }))
        ));
        // Confirm rogue endpoint never received the fee call after failing server_info.
        assert!(
            !net3
                .transport
                .calls
                .borrow()
                .iter()
                .any(|(u, m)| u == "https://rogue" && m == "fee")
        );

        // Archival lookup_tx_across_endpoints falls through from pruned primary txnNotFound to Clio.
        let archive_fake = UrlFake::new(|url, method, _| match (url, method) {
            ("https://primary", "server_info") => Ok(testnet_info()),
            ("https://primary", "tx") => Ok(ok(json!({ "error": "txnNotFound" }))),
            ("https://clio", "server_info") => Ok(testnet_info()),
            ("https://clio", "tx") => Ok(ok(json!({
                "validated": true,
                "ledger_index": 42,
                "meta": { "TransactionResult": "tesSUCCESS" }
            }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net4 = Testnet::with_failover_transport(
            archive_fake,
            vec!["https://primary".into(), "https://clio".into()],
            "faucet",
        )?;
        let tx = net4.lookup_tx_across_endpoints("AA")?;
        assert_eq!(tx["validated"], true);
        assert_eq!(tx["ledger_index"], 42);

        // Lookup fails closed if backup reports non-Testnet.
        let archive_rogue = UrlFake::new(|url, method, _| match (url, method) {
            ("https://primary", "server_info") => Ok(testnet_info()),
            ("https://primary", "tx") => Ok(ok(json!({ "error": "txnNotFound" }))),
            ("https://rogue", "server_info") => Ok(ok(json!({ "info": { "network_id": 2 } }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net5 = Testnet::with_failover_transport(
            archive_rogue,
            vec!["https://primary".into(), "https://rogue".into()],
            "faucet",
        )?;
        assert!(matches!(
            net5.lookup_tx_across_endpoints("AA"),
            Err(LedgerError::NotTestnet(NotTestnet { reported: Some(2) }))
        ));

        // All endpoints unreachable at boot returns Transport error.
        let all_down = UrlFake::new(|_, _, _| Err("down".into()));
        assert!(matches!(
            Testnet::with_failover_transport(
                all_down,
                vec!["https://a".into(), "https://b".into()],
                "faucet",
            ),
            Err(LedgerError::Transport(_))
        ));

        Ok(())
    }

    #[test]
    fn verify_required_amendments_accepts_retired_core_false_and_rejects_missing_active()
    -> Result<(), LedgerError> {
        let mut features = serde_json::Map::new();
        for (idx, name) in TESTNET_REQUIRED_AMENDMENTS.iter().enumerate() {
            features.insert(
                format!("{idx:064X}"),
                json!({ "name": name, "enabled": true, "supported": true }),
            );
        }
        // Retired core features reported enabled=false on live xrpld 3.5.0-rc6.
        for (idx, retired) in TESTNET_RETIRED_CORE_FEATURES.iter().enumerate() {
            features.insert(
                format!("{:064X}", 100 + idx),
                json!({ "name": retired, "enabled": false, "supported": true }),
            );
        }
        let fake_ok = Fake::new()
            .on("server_info", testnet_info())
            .on("feature", ok(json!({ "features": features.clone() })));
        let report = connect(fake_ok)?.verify_required_amendments()?;
        assert_eq!(report.verified_enabled.len(), 8);
        assert_eq!(report.retired_core_reported_false.len(), 3);
        assert_eq!(report.all_features.get("BatchV1_1"), Some(&true));
        assert_eq!(report.all_features.get("Checks"), Some(&false));

        // Disabling fixBatchV1_2 fails boot cleanly.
        let mut bad_features = features;
        for v in bad_features.values_mut() {
            if v.get("name").and_then(Json::as_str) == Some("fixBatchV1_2") {
                v["enabled"] = json!(false);
            }
        }
        let fake_bad = Fake::new()
            .on("server_info", testnet_info())
            .on("feature", ok(json!({ "features": bad_features })));
        let Err(err) = connect(fake_bad)?.verify_required_amendments() else {
            panic!("missing fixBatchV1_2 must fail");
        };
        assert!(err.to_string().contains("fixBatchV1_2"), "{err}");

        // Validated ledger status parses live xrpld 3.5.0-rc6 fields cleanly.
        let fake_status = Fake::new()
            .on(
                "server_info",
                ok(json!({
                    "info": {
                        "network_id": 1,
                        "complete_ledgers": "16111-98793",
                        "validated_ledger": {
                            "seq": 98_793,
                            "reserve_base_xrp": 1,
                            "reserve_inc_xrp": 0.2
                        }
                    }
                })),
            )
            .on(
                "ledger",
                ok(json!({
                    "ledger": {
                        "ledger_index": "98793",
                        "close_time": 817_763_160_u64,
                        "close_time_resolution": 10,
                        "close_flags": 0
                    }
                })),
            );
        let status = connect(fake_status)?.validated_ledger_status()?;
        assert_eq!(status.validated_seq, 98_793);
        assert_eq!(status.close_time_ripple, Some(817_763_160));
        assert_eq!(status.close_time_resolution, Some(10));
        assert_eq!(status.close_flags, 0);
        assert_eq!(status.complete_ledgers, "16111-98793");
        assert_eq!(status.reserve_base_xrp, Some(1.0));
        assert_eq!(status.reserve_inc_xrp, Some(0.2));
        Ok(())
    }

    #[test]
    fn ureq_pooled_transport_reuses_keep_alive_agent_on_loopback()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(&stream);
                let mut content_len = 0_usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body_in = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body_in);
                }
                let body = br#"{"result":{"status":"success","ok":true}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        let reply = Ureq.post(&format!("http://{addr}/"), &json!({"method":"ping"}))?;
        assert_eq!(reply["result"]["ok"], json!(true));
        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn ureq_reports_http_error_status_instead_of_json_parse_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(&stream);
                let mut content_len = 0_usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body_in = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body_in);
                }
                let body = b"<html>502 Bad Gateway</html>";
                let resp = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        let err = Ureq
            .post(&format!("http://{addr}/"), &json!({"method":"ping"}))
            .err()
            .unwrap_or_default();
        assert!(err.contains("HTTP status 502"), "got `{err}`");
        assert!(err.contains("502 Bad Gateway"), "got `{err}`");
        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn submit_falls_back_to_archival_endpoint_on_txn_not_found_after_expiry()
    -> Result<(), LedgerError> {
        let account = Account::from_seed(&test_seed())?;
        let submitted = Cell::new(false);
        let archive_fake = UrlFake::new(move |url, method, _| match (url, method) {
            ("https://primary", "server_info") => Ok(testnet_info()),
            ("https://primary", "account_info") => {
                Ok(ok(json!({ "account_data": { "Sequence": 7 } })))
            }
            ("https://primary", "ledger_current") => {
                let idx = if submitted.get() { 200 } else { 100 };
                Ok(ok(json!({ "ledger_current_index": idx })))
            }
            ("https://primary", "fee") => Ok(ok(json!({ "drops": { "open_ledger_fee": "10" } }))),
            ("https://primary", "submit") => {
                submitted.set(true);
                Ok(ok(json!({ "engine_result": "tesSUCCESS" })))
            }
            ("https://primary", "tx") => Ok(ok(json!({ "error": "txnNotFound" }))),
            ("https://clio", "server_info") => Ok(testnet_info()),
            ("https://clio", "tx") => Ok(ok(json!({
                "validated": true,
                "ledger_index": 115,
                "meta": { "TransactionResult": "tesSUCCESS" }
            }))),
            _ => Err(format!("unexpected {url} {method}")),
        });
        let net = Testnet::with_failover_transport(
            archive_fake,
            vec!["https://primary".into(), "https://clio".into()],
            "faucet",
        )?
        .with_polling(Duration::ZERO, 5);
        let receipt = net.submit(&account, &mut account_set(&account))?;
        assert!(receipt.validated);
        assert_eq!(receipt.result, "tesSUCCESS");
        assert_eq!(receipt.ledger_index, Some(115));
        assert!(
            net.transport
                .calls
                .borrow()
                .iter()
                .any(|(u, m)| u == "https://clio" && m == "tx")
        );
        Ok(())
    }
}
