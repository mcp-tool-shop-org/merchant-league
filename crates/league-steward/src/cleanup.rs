//! Ordered 3-wave between-season reserve reclamation and seat-account recycling
//! (Phase 4a Card 4a.1).
//!
//! Because Steward's Authority enables `RequireAuth`, authorized `RippleState` trust lines
//! permanently carry `lsfLowAuth`/`lsfHighAuth`, which blocks `AccountDelete` with
//! `tecHAS_OBLIGATIONS` (in addition to `AccountDelete`'s `0.2 XRP` burn and
//! `Sequence + 255 <= ledger_index` wait). Between seasons, Steward therefore executes three
//! ordered cleanup waves and **recycles** seat accounts with zero `AccountDelete` calls:
//!
//! 1. **Wave 1 — Open Contract Closure:** `EscrowCancel` + `CheckCancel`.
//! 2. **Wave 2 — Identity, Oracle, Domain & Delegation Teardown:** `CredentialDelete`,
//!    `OracleDelete`, `PermissionedDomainDelete`, and `DelegateSet` (`Permissions: []`).
//! 3. **Wave 3 — IOU Zeroing & Liquid XRP Sweep:** issuer `Clawback` on every positive
//!    Steward-issued IOU trust line, followed by sweeping excess liquid XRP above
//!    `base_reserve + owner_count * owner_reserve + recycle_buffer_drops + tx_fee` back to
//!    the Steward Master Treasury.

use std::collections::BTreeMap;

use league_core::Units;
use league_standalone::client::{StandAloneAccount, StandAloneError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::amount::parse_iou_milli_exact;
use crate::codec::clawback_iou_json;
use crate::error::StewardError;
use crate::reserve::{
    DEFAULT_BASE_RESERVE_DROPS, DEFAULT_OWNER_RESERVE_DROPS, DROPS_PER_XRP, ReserveParams,
};
use crate::testnet_submit::{TestnetSubmitter, XrplRpcClient};

/// Default liquid XRP buffer retained on recycled seat/regent accounts (`2.0 XRP`) so the
/// next season can allocate tickets and pay fees without extra faucet drips.
pub const DEFAULT_RECYCLE_BUFFER_DROPS: u64 = 2 * DROPS_PER_XRP;

/// Escrow object targeted for Wave-1 `EscrowCancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupEscrowTarget {
    /// Account owning the escrow (`Owner`).
    pub owner_address: String,
    /// `OfferSequence` identifying the escrow.
    pub offer_sequence: u32,
}

/// Credential targeted for Wave-2 `CredentialDelete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupCredentialTarget {
    /// Subject classic address.
    pub subject_address: String,
    /// ASCII credential type name (encoded to uppercase hex).
    pub credential_type_ascii: String,
}

/// Standing Regent delegation targeted for Wave-2 revocation (`DelegateSet` `Permissions: []`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupDelegationTarget {
    /// Index into `seat_accounts` granting the delegation.
    pub seat_index: usize,
    /// Authorized Standing Regent classic address.
    pub regent_address: String,
}

/// Inputs describing every ledger object to close or recycle at season end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeasonCleanupPlan {
    /// Steward Master Treasury destination classic address receiving swept liquid XRP.
    pub treasury_address: String,
    /// Wave 1: open escrows to cancel (`EscrowCancel`).
    pub escrows: Vec<CleanupEscrowTarget>,
    /// Wave 1: open 64-hex `CheckID`s to cancel (`CheckCancel`).
    pub check_ids: Vec<String>,
    /// Optional per-`CheckID` signer index into `seat_accounts` for unexpired seat-created Checks
    /// (XRPL requires an unexpired Check to be canceled by its `Account` or `Destination`, not the
    /// IOU issuer). Unlisted checks default to signing with `steward`.
    #[serde(default)]
    pub check_signers: BTreeMap<String, usize>,
    /// Wave 2: active table/tier/charter credentials to revoke (`CredentialDelete`).
    pub credentials: Vec<CleanupCredentialTarget>,
    /// Wave 2: `OracleDocumentID`s published by Steward to delete (`OracleDelete`).
    pub oracle_document_ids: Vec<u32>,
    /// Wave 2: 64-hex `PermissionedDomain` IDs owned by Steward to delete.
    pub domain_ids: Vec<String>,
    /// Wave 2: Standing Regent delegations to clear (`DelegateSet` with empty `Permissions`).
    pub delegations: Vec<CleanupDelegationTarget>,
    /// Base reserve in drops (defaults to `1 XRP`).
    pub base_reserve_drops: u64,
    /// Per-object owner reserve in drops (defaults to `0.2 XRP`).
    pub owner_reserve_drops: u64,
    /// Extra liquid XRP buffer retained per recycled account for next-season fees.
    pub recycle_buffer_drops: u64,
}

impl SeasonCleanupPlan {
    /// Construct a cleanup plan with live XRPL default reserves (`1.0 XRP` base, `0.2 XRP`
    /// owner increment, `2.0 XRP` per-account recycle buffer).
    #[must_use]
    pub fn new(treasury_address: impl Into<String>) -> Self {
        Self {
            treasury_address: treasury_address.into(),
            escrows: Vec::new(),
            check_ids: Vec::new(),
            check_signers: BTreeMap::new(),
            credentials: Vec::new(),
            oracle_document_ids: Vec::new(),
            domain_ids: Vec::new(),
            delegations: Vec::new(),
            base_reserve_drops: DEFAULT_BASE_RESERVE_DROPS,
            owner_reserve_drops: DEFAULT_OWNER_RESERVE_DROPS,
            recycle_buffer_drops: DEFAULT_RECYCLE_BUFFER_DROPS,
        }
    }
}

/// Summary of the ordered 3-wave between-season reserve reclamation run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeasonCleanupReport {
    /// Wave 1: `EscrowCancel` transactions validated.
    pub escrows_canceled: usize,
    /// Wave 1: `CheckCancel` transactions validated.
    pub checks_canceled: usize,
    /// Wave 2: `CredentialDelete` transactions validated.
    pub credentials_deleted: usize,
    /// Wave 2: `OracleDelete` transactions validated.
    pub oracles_deleted: usize,
    /// Wave 2: `PermissionedDomainDelete` transactions validated.
    pub domains_deleted: usize,
    /// Wave 2: `DelegateSet` (`Permissions: []`) revocations validated.
    pub delegations_cleared: usize,
    /// Wave 3: positive Steward-issued IOU trust lines zeroed via issuer `Clawback`.
    pub trustlines_zeroed: usize,
    /// Wave 3: total excess liquid XRP drops swept back to `treasury_address`.
    pub xrp_swept_drops: u64,
    /// Classic addresses retained cleanly for next-season recycling (never deleted).
    pub recycled_accounts: Vec<String>,
    /// Always `0`: `AccountDelete` is intentionally never submitted (`RequireAuth` recycling).
    pub account_deletes_submitted: usize,
    /// Wave 1/2 objects already absent on ledger (`tecNO_TARGET` / `tecNO_ENTRY`), treated as idempotent skips.
    #[serde(default)]
    pub objects_already_absent: usize,
    /// Non-`tesSUCCESS`, non-`tecNO_TARGET`/`tecNO_ENTRY` cleanup transaction results recorded.
    #[serde(default)]
    pub cleanup_failures: Vec<String>,
}

fn record_cleanup_outcome(
    tx_kind: &str,
    engine_result: &str,
    report: &mut SeasonCleanupReport,
    success_counter: &mut usize,
) {
    match engine_result {
        "tesSUCCESS" => *success_counter += 1,
        "tecNO_TARGET" | "tecNO_ENTRY" => report.objects_already_absent += 1,
        other => report.cleanup_failures.push(format!("{tx_kind}: {other}")),
    }
}

/// Compute the sweepable liquid XRP in drops above an account's base reserve, owner-object
/// reserves, recycle buffer, and sweep transaction fee.
#[must_use]
pub fn compute_sweepable_xrp_drops(
    balance_drops: u64,
    owner_count: u64,
    base_reserve_drops: u64,
    owner_reserve_drops: u64,
    recycle_buffer_drops: u64,
    sweep_fee_drops: u64,
) -> u64 {
    let required_floor = base_reserve_drops
        .saturating_add(owner_count.saturating_mul(owner_reserve_drops))
        .saturating_add(recycle_buffer_drops)
        .saturating_add(sweep_fee_drops);
    balance_drops.saturating_sub(required_floor)
}

pub(crate) fn query_live_reserve_params_best_effort(
    client: &dyn XrplRpcClient,
) -> (ReserveParams, bool, bool) {
    match client.rpc_call("server_info", json!({})) {
        Ok(reply) => ReserveParams::from_server_info_with_presence(&reply),
        Err(_) => (ReserveParams::default(), false, false),
    }
}

pub(crate) fn collect_positive_steward_ious_for_seat(
    client: &dyn XrplRpcClient,
    steward_address: &str,
    seat_address: &str,
) -> Result<Vec<(String, Units)>, StewardError> {
    const MAX_ACCOUNT_LINES_PAGES: usize = 64;
    let mut marker: Option<Value> = None;
    let mut positive_ious = Vec::new();
    let mut completed_pages = false;
    for _ in 0..MAX_ACCOUNT_LINES_PAGES {
        let mut params = json!({
            "account": seat_address,
            "peer": steward_address,
            "ledger_index": "validated",
            "limit": 400
        });
        if let Some(m) = marker.take() {
            params["marker"] = m;
        }
        let lines_reply = client.rpc_call("account_lines", params)?;
        let lines = lines_reply
            .get("lines")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                StewardError::Protocol(format!(
                    "account_lines reply for {seat_address} missing `lines` array"
                ))
            })?;
        for line in lines {
            let Some(currency) = line.get("currency").and_then(Value::as_str) else {
                continue;
            };
            let Some(balance_str) = line.get("balance").and_then(Value::as_str) else {
                continue;
            };
            let milli = parse_iou_milli_exact(balance_str)?;
            if milli > 0 {
                positive_ious.push((currency.to_owned(), milli));
            }
        }
        match lines_reply.get("marker") {
            Some(m) if !m.is_null() => marker = Some(m.clone()),
            _ => {
                completed_pages = true;
                break;
            }
        }
    }
    if !completed_pages {
        return Err(StewardError::Protocol(format!(
            "account_lines pagination for {seat_address} exceeded {MAX_ACCOUNT_LINES_PAGES} pages with remaining marker"
        )));
    }
    Ok(positive_ious)
}

/// Execute the ordered 3-wave between-season cleanup and account recycling procedure over
/// any [`XrplRpcClient`] (`Testnet` or `StandAlone`).
///
/// Order is strictly enforced:
/// - **Wave 1:** `EscrowCancel`, `CheckCancel`.
/// - **Wave 2:** `CredentialDelete`, `OracleDelete`, `PermissionedDomainDelete`,
///   `DelegateSet(Permissions: [])`.
/// - **Wave 3:** issuer `Clawback` zeroing every positive Steward-issued IOU trust line on
///   each seat, followed by excess liquid XRP `Payment` sweeps from seats and Regents back
///   to `plan.treasury_address`.
pub fn execute_three_wave_cleanup(
    client: &dyn XrplRpcClient,
    submitter: &TestnetSubmitter,
    steward: &StandAloneAccount,
    seat_accounts: &[StandAloneAccount],
    regent_accounts: &[Option<StandAloneAccount>],
    plan: &SeasonCleanupPlan,
) -> Result<SeasonCleanupReport, StewardError> {
    let mut report = SeasonCleanupReport {
        escrows_canceled: 0,
        checks_canceled: 0,
        credentials_deleted: 0,
        oracles_deleted: 0,
        domains_deleted: 0,
        delegations_cleared: 0,
        trustlines_zeroed: 0,
        xrp_swept_drops: 0,
        recycled_accounts: Vec::new(),
        account_deletes_submitted: 0,
        objects_already_absent: 0,
        cleanup_failures: Vec::new(),
    };

    // --- Wave 1: Open contract closure (`EscrowCancel` + `CheckCancel`) ---
    for escrow in &plan.escrows {
        let tx = json!({
            "TransactionType": "EscrowCancel",
            "Account": steward.address(),
            "Owner": escrow.owner_address,
            "OfferSequence": escrow.offer_sequence
        });
        let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, false)?;
        let mut count = report.escrows_canceled;
        record_cleanup_outcome(
            "EscrowCancel",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.escrows_canceled = count;
    }
    for check_id in &plan.check_ids {
        let signer = plan
            .check_signers
            .get(check_id)
            .and_then(|&idx| seat_accounts.get(idx))
            .unwrap_or(steward);
        let tx = json!({
            "TransactionType": "CheckCancel",
            "Account": signer.address(),
            "CheckID": check_id
        });
        let receipt = submitter.submit_raw_json_reliable(client, signer, tx, None, None, false)?;
        let mut count = report.checks_canceled;
        record_cleanup_outcome(
            "CheckCancel",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.checks_canceled = count;
    }

    // --- Wave 2: Identity, Oracle, Domain & Delegation teardown ---
    for cred in &plan.credentials {
        let cred_hex = hex::encode_upper(cred.credential_type_ascii.as_bytes());
        let tx = json!({
            "TransactionType": "CredentialDelete",
            "Account": steward.address(),
            "Subject": cred.subject_address,
            "Issuer": steward.address(),
            "CredentialType": cred_hex
        });
        let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, false)?;
        let mut count = report.credentials_deleted;
        record_cleanup_outcome(
            "CredentialDelete",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.credentials_deleted = count;
    }
    for &doc_id in &plan.oracle_document_ids {
        let tx = json!({
            "TransactionType": "OracleDelete",
            "Account": steward.address(),
            "OracleDocumentID": doc_id
        });
        let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, false)?;
        let mut count = report.oracles_deleted;
        record_cleanup_outcome(
            "OracleDelete",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.oracles_deleted = count;
    }
    for domain_id in &plan.domain_ids {
        let tx = json!({
            "TransactionType": "PermissionedDomainDelete",
            "Account": steward.address(),
            "DomainID": domain_id
        });
        let receipt = submitter.submit_raw_json_reliable(client, steward, tx, None, None, false)?;
        let mut count = report.domains_deleted;
        record_cleanup_outcome(
            "PermissionedDomainDelete",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.domains_deleted = count;
    }
    for del in &plan.delegations {
        let seat_acc = seat_accounts.get(del.seat_index).ok_or_else(|| {
            StewardError::Protocol(format!(
                "cleanup delegation seat_index {} out of bounds",
                del.seat_index
            ))
        })?;
        let tx = json!({
            "TransactionType": "DelegateSet",
            "Account": seat_acc.address(),
            "Authorize": del.regent_address,
            "Permissions": []
        });
        let receipt =
            submitter.submit_raw_json_reliable(client, seat_acc, tx, None, None, false)?;
        let mut count = report.delegations_cleared;
        record_cleanup_outcome(
            "DelegateSet",
            &receipt.engine_result,
            &mut report,
            &mut count,
        );
        report.delegations_cleared = count;
    }

    // --- Wave 3: Zero Steward-issued IOU trust lines via Clawback + sweep excess liquid XRP ---
    for seat_acc in seat_accounts {
        let positive_ious =
            collect_positive_steward_ious_for_seat(client, steward.address(), seat_acc.address())?;
        for (currency, milli) in positive_ious {
            let claw_tx =
                clawback_iou_json(steward.address(), seat_acc.address(), &currency, milli)?;
            let receipt =
                submitter.submit_raw_json_reliable(client, steward, claw_tx, None, None, true)?;
            if receipt.engine_result != "tesSUCCESS" {
                return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                    tx_type: "Clawback".to_owned(),
                    result: receipt.engine_result,
                }));
            }
            report.trustlines_zeroed += 1;
        }
    }

    // Calibrate reserve floors & fee headroom from live `server_info` when present.
    let (live_params, has_live_base, has_live_inc) = query_live_reserve_params_best_effort(client);
    let base_reserve_drops = if has_live_base {
        live_params.base_reserve_drops
    } else {
        plan.base_reserve_drops
    };
    let owner_reserve_drops = if has_live_inc {
        live_params.owner_reserve_drops
    } else {
        plan.owner_reserve_drops
    };
    let estimated_fee_drops = 100_u64.max(live_params.base_fee_drops.saturating_mul(2));

    // Sweep excess liquid XRP from every seat and regent account back to Master Treasury,
    // leaving reserve + recycle buffer intact so accounts are recycled without AccountDelete.
    let sweep_candidates: Vec<&StandAloneAccount> = seat_accounts
        .iter()
        .chain(regent_accounts.iter().filter_map(Option::as_ref))
        .collect();
    for acc in sweep_candidates {
        report.recycled_accounts.push(acc.address().to_string());
        if acc.address() == plan.treasury_address {
            continue;
        }
        let info = client.rpc_call(
            "account_info",
            json!({
                "account": acc.address(),
                "ledger_index": "validated"
            }),
        )?;
        let Some(data) = info.get("account_data") else {
            continue;
        };
        let balance_drops = data
            .get("Balance")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let owner_count = data.get("OwnerCount").and_then(Value::as_u64).unwrap_or(0);
        let sweepable = compute_sweepable_xrp_drops(
            balance_drops,
            owner_count,
            base_reserve_drops,
            owner_reserve_drops,
            plan.recycle_buffer_drops,
            estimated_fee_drops,
        );
        if sweepable > 0 {
            let sweep_tx = json!({
                "TransactionType": "Payment",
                "Account": acc.address(),
                "Destination": plan.treasury_address,
                "Amount": sweepable.to_string()
            });
            let receipt =
                submitter.submit_raw_json_reliable(client, acc, sweep_tx, None, None, true)?;
            if receipt.engine_result != "tesSUCCESS" {
                return Err(StewardError::StandAlone(StandAloneError::TxFailed {
                    tx_type: "Payment".to_owned(),
                    result: receipt.engine_result,
                }));
            }
            report.xrp_swept_drops = report.xrp_swept_drops.saturating_add(sweepable);
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testnet_submit::SubmitPolicy;
    use league_ledger::client::{Testnet, Transport};
    use std::cell::RefCell;
    use std::time::Duration;
    use xrpl::core::binarycodec::decode;

    struct CleanupTransport<F>(RefCell<F>);
    impl<F: FnMut(&str, &Value) -> Result<Value, String>> Transport for CleanupTransport<F> {
        fn post(&self, _url: &str, body: &Value) -> Result<Value, String> {
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = body
                .get("params")
                .and_then(|p| p.get(0))
                .cloned()
                .unwrap_or_else(|| json!({}));
            (self.0.borrow_mut())(method, &params)
        }
    }

    #[test]
    fn compute_sweepable_xrp_drops_respects_reserves_buffer_and_fee() {
        // 10 XRP balance, 10 objects (2 XRP owner reserve), 1 XRP base, 2 XRP buffer, 100 drops fee -> 4.9999 XRP.
        assert_eq!(
            compute_sweepable_xrp_drops(
                10_000_000,
                10,
                DEFAULT_BASE_RESERVE_DROPS,
                DEFAULT_OWNER_RESERVE_DROPS,
                DEFAULT_RECYCLE_BUFFER_DROPS,
                100
            ),
            4_999_900
        );
        // Under-floor balance sweeps 0 drops cleanly.
        assert_eq!(
            compute_sweepable_xrp_drops(
                3_000_000,
                5,
                DEFAULT_BASE_RESERVE_DROPS,
                DEFAULT_OWNER_RESERVE_DROPS,
                DEFAULT_RECYCLE_BUFFER_DROPS,
                100
            ),
            0
        );
    }

    #[test]
    fn three_wave_cleanup_runs_in_exact_order_and_never_submits_account_delete() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s0: {e}"));
        let regent0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("r0: {e}"));
        let treasury = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("tr: {e}"));
        let seat0_addr = seat0.address().to_string();
        let regent0_addr = regent0.address().to_string();
        let steward_addr = steward.address().to_string();

        let observed_tx_types = std::rc::Rc::new(RefCell::new(Vec::<String>::new()));
        let observed_tx_types_cb = std::rc::Rc::clone(&observed_tx_types);
        let t = CleanupTransport(RefCell::new(move |method: &str, params: &Value| {
            match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1000-50000",
                            "validated_ledger": { "seq": 50_000 }
                        }
                    }
                })),
                "fee" => Ok(json!({
                    "result": {
                        "drops": { "base_fee": "10", "open_ledger_fee": "10", "minimum_fee": "10" },
                        "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                    }
                })),
                "account_info" => {
                    let acct = params["account"].as_str().unwrap_or_default();
                    let (bal, owners) = if acct == seat0_addr {
                        ("25000000", 12_u64) // 25 XRP, 12 objects -> base 1 + 2.4 + 2 = 5.4 XRP floor -> sweeps ~19.5999 XRP
                    } else if acct == regent0_addr {
                        ("5000000", 0_u64) // 5 XRP, 0 objects -> base 1 + 2 = 3 XRP floor -> sweeps 1.9999 XRP
                    } else {
                        ("500000000", 2_u64)
                    };
                    Ok(json!({
                        "result": {
                            "account_data": {
                                "Sequence": 10,
                                "Balance": bal,
                                "OwnerCount": owners
                            }
                        }
                    }))
                }
                "account_lines" => Ok(json!({
                    "result": {
                        "lines": [
                            { "account": steward_addr, "currency": "MKT", "balance": "125.5", "limit": "1000000" },
                            { "account": steward_addr, "currency": "R00", "balance": "0", "limit": "1000000" }
                        ]
                    }
                })),
                "submit" => {
                    let blob = params["tx_blob"].as_str().unwrap_or_default();
                    let decoded = decode(blob).unwrap_or_else(|e| panic!("decode: {e}"));
                    // Confirm canonical Testnet serialization omitted NetworkID!
                    assert!(decoded.get("NetworkID").is_none());
                    let tx_type = decoded["TransactionType"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    assert_ne!(tx_type, "AccountDelete");
                    observed_tx_types_cb.borrow_mut().push(tx_type);
                    Ok(json!({ "result": { "engine_result": "tesSUCCESS" } }))
                }
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 50_001,
                        "meta": { "TransactionResult": "tesSUCCESS" }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            }
        }));

        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 4,
            ..SubmitPolicy::default()
        });

        let mut plan = SeasonCleanupPlan::new(treasury.address());
        plan.escrows.push(CleanupEscrowTarget {
            owner_address: seat0.address().to_string(),
            offer_sequence: 19,
        });
        plan.check_ids.push("AA".repeat(32));
        plan.check_signers.insert("AA".repeat(32), 0);
        plan.credentials.push(CleanupCredentialTarget {
            subject_address: seat0.address().to_string(),
            credential_type_ascii: "CREDIT_AAA".to_string(),
        });
        plan.oracle_document_ids.push(1);
        plan.domain_ids.push("BB".repeat(32));
        plan.delegations.push(CleanupDelegationTarget {
            seat_index: 0,
            regent_address: regent0.address().to_string(),
        });

        let report = execute_three_wave_cleanup(
            &client,
            &submitter,
            &steward,
            &[seat0],
            &[Some(regent0)],
            &plan,
        )
        .unwrap_or_else(|e| panic!("cleanup: {e}"));

        assert_eq!(report.escrows_canceled, 1);
        assert_eq!(report.checks_canceled, 1);
        assert_eq!(report.credentials_deleted, 1);
        assert_eq!(report.oracles_deleted, 1);
        assert_eq!(report.domains_deleted, 1);
        assert_eq!(report.delegations_cleared, 1);
        assert_eq!(report.trustlines_zeroed, 1); // CRED zeroed, R00 already 0 skipped!
        assert_eq!(report.xrp_swept_drops, 19_599_900 + 1_999_900);
        assert_eq!(report.recycled_accounts.len(), 2);
        assert_eq!(report.account_deletes_submitted, 0);

        // Verify strict 3-wave transaction ordering!
        let tx_order = observed_tx_types.borrow().clone();
        assert_eq!(
            tx_order,
            vec![
                "EscrowCancel",
                "CheckCancel",
                "CredentialDelete",
                "OracleDelete",
                "PermissionedDomainDelete",
                "DelegateSet",
                "Clawback",
                "Payment",
                "Payment",
            ]
        );
    }

    #[test]
    fn cleanup_handles_oob_delegation_self_treasury_and_zero_sweepable_balance() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s0: {e}"));
        let seat1 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s1: {e}"));
        let seat0_addr = seat0.address().to_string();

        let t = CleanupTransport(RefCell::new(move |method: &str, params: &Value| {
            match method {
                "server_info" => Ok(json!({
                    "result": {
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1-100",
                            "validated_ledger": { "seq": 100 }
                        }
                    }
                })),
                "fee" => Ok(json!({
                    "result": {
                        "drops": { "base_fee": "10", "open_ledger_fee": "10", "minimum_fee": "10" },
                        "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                    }
                })),
                "account_lines" => Ok(json!({ "result": { "lines": [] } })),
                "account_info" => {
                    // seat1 holds only 2 XRP -> 0 sweepable!
                    let acct = params["account"].as_str().unwrap_or_default();
                    let bal = if acct == seat0_addr {
                        "10000000"
                    } else {
                        "2000000"
                    };
                    Ok(json!({
                        "result": {
                            "account_data": { "Sequence": 1, "Balance": bal, "OwnerCount": 0 }
                        }
                    }))
                }
                "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 101,
                        "meta": { "TransactionResult": "tecNO_TARGET" }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            }
        }));
        let client = Testnet::with_transport(t, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            ..SubmitPolicy::default()
        });

        // Out-of-bounds seat_index returns Protocol error.
        let mut bad_plan = SeasonCleanupPlan::new(seat0.address());
        bad_plan.delegations.push(CleanupDelegationTarget {
            seat_index: 5,
            regent_address: seat1.address().to_string(),
        });
        assert!(
            execute_three_wave_cleanup(&client, &submitter, &steward, &[seat0], &[None], &bad_plan)
                .is_err()
        );

        // Self-treasury + below-floor account + tecNO_TARGET escrow cancel complete cleanly with 0 swept drops.
        let seat0_again =
            StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s: {e}"));
        let mut ok_plan = SeasonCleanupPlan::new(seat0_again.address());
        ok_plan.escrows.push(CleanupEscrowTarget {
            owner_address: seat1.address().to_string(),
            offer_sequence: 9,
        });
        let rep = execute_three_wave_cleanup(
            &client,
            &submitter,
            &steward,
            &[seat0_again, seat1],
            &[None, None],
            &ok_plan,
        )
        .unwrap_or_else(|e| panic!("ok plan: {e}"));
        assert_eq!(rep.escrows_canceled, 0); // tecNO_TARGET did not abort or increment!
        assert_eq!(rep.objects_already_absent, 1);
        assert!(rep.cleanup_failures.is_empty());
        assert_eq!(rep.xrp_swept_drops, 0);
        assert_eq!(rep.recycled_accounts.len(), 2);
        assert_eq!(rep.account_deletes_submitted, 0);

        // Serde round-trip for SeasonCleanupPlan and SeasonCleanupReport.
        let plan_json = serde_json::to_string(&ok_plan).unwrap_or_else(|e| panic!("ser plan: {e}"));
        let plan_rt: SeasonCleanupPlan =
            serde_json::from_str(&plan_json).unwrap_or_else(|e| panic!("de plan: {e}"));
        assert_eq!(ok_plan, plan_rt);
        let rep_json = serde_json::to_string(&rep).unwrap_or_else(|e| panic!("ser rep: {e}"));
        let rep_rt: SeasonCleanupReport =
            serde_json::from_str(&rep_json).unwrap_or_else(|e| panic!("de rep: {e}"));
        assert_eq!(rep, rep_rt);
    }

    #[test]
    fn wave3_account_lines_paginates_across_markers_and_fails_closed_at_page_cap() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s0: {e}"));
        let treasury = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("tr: {e}"));
        let steward_addr = steward.address().to_owned();
        let seat0_addr = seat0.address().to_owned();

        let paginated_transport = CleanupTransport(RefCell::new(
            move |method: &str, params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1000-50000",
                            "validated_ledger": { "seq": 50_000 }
                        }
                    }
                })),
                "fee" => Ok(json!({
                    "result": {
                        "drops": { "base_fee": "10", "open_ledger_fee": "10", "minimum_fee": "10" },
                        "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                    }
                })),
                "account_info" => Ok(json!({
                    "result": {
                        "account_data": {
                            "Sequence": 10,
                            "Balance": "3000000",
                            "OwnerCount": 0
                        }
                    }
                })),
                "account_lines" => {
                    assert_eq!(params["account"].as_str(), Some(seat0_addr.as_str()));
                    if params.get("marker").and_then(Value::as_str) == Some("page-2") {
                        Ok(json!({
                            "result": {
                                "lines": [
                                    { "account": steward_addr, "currency": "R00", "balance": "42.5", "limit": "1000000" }
                                ]
                            }
                        }))
                    } else {
                        assert!(params.get("marker").is_none());
                        Ok(json!({
                            "result": {
                                "lines": [
                                    { "account": steward_addr, "currency": "MKT", "balance": "0", "limit": "1000000" }
                                ],
                                "marker": "page-2"
                            }
                        }))
                    }
                }
                "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 50_001,
                        "meta": { "TransactionResult": "tesSUCCESS" }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client =
            Testnet::with_transport(paginated_transport, "https://s.altnet", "https://faucet")
                .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            ..SubmitPolicy::default()
        });
        let plan = SeasonCleanupPlan::new(treasury.address());
        let seat0_copy = seat0
            .clone_ed25519()
            .unwrap_or_else(|e| panic!("clone seat0: {e}"));
        let rep = execute_three_wave_cleanup(
            &client,
            &submitter,
            &steward,
            &[seat0_copy],
            &[None],
            &plan,
        )
        .unwrap_or_else(|e| panic!("paginated wave 3: {e}"));
        assert_eq!(
            rep.trustlines_zeroed, 1,
            "IOU on account_lines page 2 must be clawed back"
        );

        // If `account_lines` keeps returning a non-null marker past 64 pages, cleanup MUST fail closed.
        let runaway_transport = CleanupTransport(RefCell::new(
            move |method: &str, _params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1000-50000",
                            "validated_ledger": { "seq": 50_000 }
                        }
                    }
                })),
                "account_lines" => Ok(json!({
                    "result": {
                        "lines": [],
                        "marker": "next-forever"
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let runaway_client =
            Testnet::with_transport(runaway_transport, "https://s.altnet", "https://faucet")
                .unwrap_or_else(|e| panic!("runaway client: {e}"));
        let Err(err) = execute_three_wave_cleanup(
            &runaway_client,
            &submitter,
            &steward,
            &[seat0],
            &[None],
            &plan,
        ) else {
            panic!("non-null account_lines marker past 64 pages must fail closed");
        };
        assert!(err.to_string().contains("exceeded 64 pages"));
    }

    #[test]
    fn execute_three_wave_cleanup_calibrates_live_reserve_and_fee_from_server_info() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s0: {e}"));
        let treasury = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("tr: {e}"));

        // Live server_info reports base=2 XRP, owner_inc=0.5 XRP, base_fee=0.0005 XRP (500 drops -> 1000 drops headroom).
        let live_transport = CleanupTransport(RefCell::new(
            move |method: &str, _params: &Value| match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": 1,
                            "complete_ledgers": "1000-50000",
                            "validated_ledger": {
                                "seq": 50_000,
                                "reserve_base_xrp": 2.0,
                                "reserve_inc_xrp": 0.5,
                                "base_fee_xrp": 0.0005
                            }
                        }
                    }
                })),
                "fee" => Ok(json!({
                    "result": {
                        "drops": { "base_fee": "500", "open_ledger_fee": "500", "minimum_fee": "500" },
                        "levels": { "reference_level": "256", "open_ledger_level": "256", "minimum_level": "256" }
                    }
                })),
                "account_lines" => Ok(json!({ "result": { "lines": [] } })),
                "account_info" => Ok(json!({
                    "result": {
                        "account_data": {
                            "Sequence": 10,
                            "Balance": "10000000",
                            "OwnerCount": 4
                        }
                    }
                })),
                "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                "tx" => Ok(json!({
                    "result": {
                        "validated": true,
                        "ledger_index": 50_001,
                        "meta": { "TransactionResult": "tesSUCCESS" }
                    }
                })),
                _ => Err(format!("unexpected {method}")),
            },
        ));
        let client = Testnet::with_transport(live_transport, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            ..SubmitPolicy::default()
        });
        let plan = SeasonCleanupPlan::new(treasury.address());
        let rep =
            execute_three_wave_cleanup(&client, &submitter, &steward, &[seat0], &[None], &plan)
                .unwrap_or_else(|e| panic!("calibrated cleanup: {e}"));
        // 10_000_000 - (2_000_000 base + 4 * 500_000 owner + 2_000_000 buffer + 1_000 headroom) = 3_999_000 drops!
        assert_eq!(rep.xrp_swept_drops, 3_999_000);
    }

    #[test]
    fn cleanup_records_non_tes_success_failures_without_masking_errors() {
        let steward = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("st: {e}"));
        let seat0 = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("s0: {e}"));
        let treasury = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("tr: {e}"));
        let transport =
            CleanupTransport(RefCell::new(
                move |method: &str, _params: &Value| match method {
                    "server_info" => Ok(json!({
                        "result": {
                            "status": "success",
                            "info": {
                                "network_id": 1,
                                "complete_ledgers": "1000-50000",
                                "validated_ledger": { "seq": 50_000 }
                            }
                        }
                    })),
                    "fee" => Ok(json!({
                        "result": { "drops": { "base_fee": "10", "open_ledger_fee": "10" } }
                    })),
                    "account_lines" => Ok(json!({ "result": { "lines": [] } })),
                    "account_info" => Ok(json!({
                        "result": {
                            "account_data": { "Sequence": 1, "Balance": "3000000", "OwnerCount": 0 }
                        }
                    })),
                    "submit" => Ok(json!({ "result": { "engine_result": "tesSUCCESS" } })),
                    "tx" => Ok(json!({
                        "result": {
                            "validated": true,
                            "ledger_index": 50_001,
                            "meta": { "TransactionResult": "tecNO_PERMISSION" }
                        }
                    })),
                    _ => Err(format!("unexpected {method}")),
                },
            ));
        let client = Testnet::with_transport(transport, "https://s.altnet", "https://faucet")
            .unwrap_or_else(|e| panic!("client: {e}"));
        let submitter = TestnetSubmitter::new(SubmitPolicy {
            poll_interval: Duration::ZERO,
            max_polls_per_attempt: 2,
            ..SubmitPolicy::default()
        });
        let mut plan = SeasonCleanupPlan::new(treasury.address());
        plan.escrows.push(CleanupEscrowTarget {
            owner_address: seat0.address().to_owned(),
            offer_sequence: 11,
        });
        let rep =
            execute_three_wave_cleanup(&client, &submitter, &steward, &[seat0], &[None], &plan)
                .unwrap_or_else(|e| panic!("cleanup: {e}"));
        assert_eq!(rep.escrows_canceled, 0);
        assert_eq!(rep.objects_already_absent, 0);
        assert_eq!(
            rep.cleanup_failures,
            vec!["EscrowCancel: tecNO_PERMISSION".to_owned()]
        );
    }
}
