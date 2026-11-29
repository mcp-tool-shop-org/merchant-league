//! Merchant League ledger access. **XRPL Testnet only.**
//!
//! The game never talks to any network but the XRPL Testnet. The endpoints
//! below are the only ones the code knows, and every connection must pass
//! [`require_testnet`] before anything else is sent. A server that reports a
//! different network id, or none, is refused.
//!
//! Transactions are built and signed with xrpl-rust (vendored with upstream's
//! security fix; see `vendor/xrpl-rust/VENDORED.md`) and submitted through
//! [`client::Testnet`].

use std::fmt;

pub mod client;
pub mod escrow;

pub use escrow::{
    ESCROW_FINISH_DEFAULT_FEE_DROPS, ESCROW_FINISH_FULFILLMENT_BYTES, condition_hex,
    escrow_condition, escrow_finish_base_drops_for_fulfillment, escrow_finish_min_fee_drops,
    fulfillment_hex,
};
pub use league_error::{StructuredError, ToStructuredError, scrub_secret_text};

pub(crate) fn upper_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// The Testnet's network id, as its servers report it in `server_info`
/// (measured on 2026-11-29: `xrpld 3.5.0-rc6`, `network_id` 1).
pub const TESTNET_NETWORK_ID: u32 = 1;

/// Maximum XRPL `network_id` whose transactions MUST omit `NetworkID` from canonical
/// transaction JSON (`XLS-38` / `rippled`: `network_id <= 1024`, including Testnet `1`,
/// rejects explicit `NetworkID` with `telNETWORK_ID_MAKES_TX_NON_CANONICAL`).
pub const NETWORK_ID_OMIT_MAX: u32 = 1024;

/// Return `Some(network_id)` only when canonical XRPL serialization requires the
/// `NetworkID` field (`network_id > 1024`, such as stand-alone `21337`), and `None`
/// when `NetworkID` must be omitted (including public Testnet `network_id == 1`).
#[must_use]
pub const fn canonical_tx_network_id(network_id: u32) -> Option<u32> {
    if network_id > NETWORK_ID_OMIT_MAX {
        Some(network_id)
    } else {
        None
    }
}

/// The primary public Testnet JSON-RPC endpoint.
pub const TESTNET_JSON_RPC: &str = "https://s.altnet.rippletest.net:51234";

/// Secondary archival Clio JSON-RPC endpoint on the public Testnet.
pub const TESTNET_CLIO_RPC: &str = "https://clio.altnet.rippletest.net:51234";

/// Tertiary public Testnet JSON-RPC endpoint operated by XRPL Labs.
pub const TESTNET_XRPL_LABS_RPC: &str = "https://testnet.xrpl-labs.com";

/// Ordered public Testnet JSON-RPC failover pool (primary -> archival Clio -> tertiary).
pub const TESTNET_RPC_ENDPOINTS: &[&str] =
    &[TESTNET_JSON_RPC, TESTNET_CLIO_RPC, TESTNET_XRPL_LABS_RPC];

/// The public Testnet WebSocket endpoint.
pub const TESTNET_WEBSOCKET: &str = "wss://s.altnet.rippletest.net:51233";

/// The public Testnet faucet. Called once per player per season.
pub const TESTNET_FAUCET: &str = "https://faucet.altnet.rippletest.net/accounts";

/// Active XRPL amendments that Steward must verify as `enabled: true` via `feature` RPC
/// on public Testnet boot (verified live on `s.altnet` `xrpld 3.5.0-rc6`, 2026-11-29).
///
/// Retired core-protocol features (`Checks`, `TicketBatch`, `Clawback`) report
/// `enabled: false, supported: true` in `feature` RPC once retired into core protocol
/// and MUST NOT be asserted `enabled: true` here.
pub const TESTNET_REQUIRED_AMENDMENTS: &[&str] = &[
    "BatchV1_1",
    "fixBatchV1_2",
    "PermissionDelegationV1_1",
    "fixCleanup3_4_0",
    "TokenEscrow",
    "PermissionedDomains",
    "Credentials",
    "PriceOracle",
];

/// Core-protocol features that `xrpld 3.5+` reports as `enabled: false` in `feature` RPC
/// because they have been retired into core protocol rather than disabled.
pub const TESTNET_RETIRED_CORE_FEATURES: &[&str] = &["Checks", "TicketBatch", "Clawback"];

/// A server is not the Testnet, so the game will not use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotTestnet {
    /// The network id the server reported, if it reported one.
    pub reported: Option<u32>,
}

impl fmt::Display for NotTestnet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reported {
            Some(id) => write!(
                f,
                "this server is on network {id}, not the XRPL Testnet (network {TESTNET_NETWORK_ID}); Merchant League plays on Testnet only"
            ),
            None => write!(
                f,
                "this server reports no network id, so it cannot be confirmed as the XRPL Testnet; Merchant League plays on Testnet only"
            ),
        }
    }
}

impl std::error::Error for NotTestnet {}

impl NotTestnet {
    /// Stable `SCREAMING_SNAKE_CASE` error identifier.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "NOT_TESTNET"
    }
}

impl ToStructuredError for NotTestnet {
    fn to_structured_error(&self) -> StructuredError {
        StructuredError::new(
            self.code(),
            self.to_string(),
            "connect only to an XRPL Testnet node reporting network_id 1",
            false,
        )
    }
}

/// Accept a server only if it reports the Testnet's network id.
///
/// `reported` is the `network_id` from the server's `server_info`. A server
/// that leaves it out is refused: the game must know where it is playing.
pub fn require_testnet(reported: Option<u32>) -> Result<(), NotTestnet> {
    match reported {
        Some(TESTNET_NETWORK_ID) => Ok(()),
        other => Err(NotTestnet { reported: other }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_testnet_is_accepted() {
        assert_eq!(require_testnet(Some(1)), Ok(()));
    }

    #[test]
    fn every_other_network_is_refused() {
        for id in [0, 2, 21337, u32::MAX] {
            assert_eq!(
                require_testnet(Some(id)),
                Err(NotTestnet { reported: Some(id) })
            );
        }
    }

    #[test]
    fn a_server_with_no_network_id_is_refused() {
        assert_eq!(require_testnet(None), Err(NotTestnet { reported: None }));
    }

    // These two are the Testnet guarantee that the grep checks used to try
    // to hold. A changed constant, or another `Ok` arm in require_testnet
    // (say for Mainnet's 0, or for no id), fails them.

    #[test]
    fn the_testnet_network_id_is_1() {
        assert_eq!(TESTNET_NETWORK_ID, 1);
    }

    #[test]
    fn only_network_1_is_accepted_across_the_whole_range() {
        let low = 0..=65_536u32;
        let high = (u32::MAX - 65_536)..=u32::MAX;
        let accepted: Vec<u32> = low
            .chain(high)
            .filter(|&id| require_testnet(Some(id)).is_ok())
            .collect();
        assert_eq!(accepted, vec![1]);
        for id in [0, 2, 1_000, 21_337, 1 << 31, u32::MAX] {
            assert_eq!(
                require_testnet(Some(id)),
                Err(NotTestnet { reported: Some(id) })
            );
        }
        assert!(require_testnet(None).is_err());
    }

    #[test]
    fn the_refusal_says_testnet_only() {
        let other = NotTestnet { reported: Some(0) }.to_string();
        assert!(other.contains("network 0"));
        assert!(other.contains("Testnet only"));
        let missing = NotTestnet { reported: None }.to_string();
        assert!(missing.contains("no network id"));
        assert!(missing.contains("Testnet only"));
    }

    #[test]
    fn every_known_endpoint_is_a_testnet_host() {
        for url in [
            TESTNET_JSON_RPC,
            TESTNET_CLIO_RPC,
            TESTNET_XRPL_LABS_RPC,
            TESTNET_WEBSOCKET,
            TESTNET_FAUCET,
        ] {
            let is_known_testnet =
                url.contains(".altnet.rippletest.net") || url.contains("testnet.xrpl-labs.com");
            assert!(is_known_testnet, "{url}");
        }
        assert_eq!(TESTNET_RPC_ENDPOINTS.len(), 3);
        assert_eq!(TESTNET_RPC_ENDPOINTS[0], TESTNET_JSON_RPC);
    }

    #[test]
    fn canonical_network_id_omits_testnet_and_keeps_standalone() {
        assert_eq!(canonical_tx_network_id(0), None);
        assert_eq!(canonical_tx_network_id(TESTNET_NETWORK_ID), None);
        assert_eq!(canonical_tx_network_id(NETWORK_ID_OMIT_MAX), None);
        assert_eq!(canonical_tx_network_id(1025), Some(1025));
        assert_eq!(canonical_tx_network_id(21_337), Some(21_337));
        assert_eq!(TESTNET_REQUIRED_AMENDMENTS.len(), 8);
        for retired in TESTNET_RETIRED_CORE_FEATURES {
            assert!(
                !TESTNET_REQUIRED_AMENDMENTS.contains(retired),
                "retired core feature {retired} must not be asserted in TESTNET_REQUIRED_AMENDMENTS"
            );
        }
    }

    #[test]
    fn not_testnet_implements_structured_error_and_scrubs_secrets() {
        assert_eq!(
            std::any::TypeId::of::<StructuredError>(),
            std::any::TypeId::of::<league_error::StructuredError>()
        );
        for err in [
            NotTestnet { reported: Some(0) },
            NotTestnet { reported: None },
        ] {
            let se = err.to_structured_error();
            assert_eq!(se.code, "NOT_TESTNET");
            assert!(!se.retryable);
            assert!(se.cause.is_none());
            assert!(se.hint.contains("network_id 1"));
            let json = se
                .to_json_string()
                .unwrap_or_else(|e| panic!("json serialize: {e}"));
            assert!(json.contains("\"code\":\"NOT_TESTNET\""));
            assert!(!json.contains("\"cause\""));
        }

        let ed_seed = "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r";
        let secp_seed = "sp5fghtJtpUorTwvof1NpDXAzNwf5";
        let scrubbed = scrub_secret_text(&format!(
            "Bearer tok123 sk-or-v1-abc OPENROUTER_API_KEY=secretval {ed_seed} {secp_seed}"
        ));
        assert!(!scrubbed.contains("tok123"));
        assert!(!scrubbed.contains("sk-or-v1-abc"));
        assert!(!scrubbed.contains("secretval"));
        assert!(!scrubbed.contains(ed_seed));
        assert!(!scrubbed.contains(secp_seed));
        assert_eq!(scrub_secret_text(&scrubbed), scrubbed);
    }
}
