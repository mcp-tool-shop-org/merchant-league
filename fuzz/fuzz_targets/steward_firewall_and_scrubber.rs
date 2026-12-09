#![no_main]

use league_error::{looks_like_xrpl_family_seed, scrub_secret_text};
use league_steward::{
    MemoFirewall, codec::extract_created_ledger_index, validate_loopback_bind_host,
    validate_regent_delegated_tx,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = looks_like_xrpl_family_seed(data);

    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(data) {
        let mut fw = MemoFirewall::new(
            "rStewardFuzzAddress111111111111111".to_string(),
            &[
                "rSeat0FuzzAddress11111111111111111".to_string(),
                "rSeat1FuzzAddress11111111111111111".to_string(),
            ],
        );
        let _ = fw.inspect_tx(&val);
        let _ = validate_regent_delegated_tx(&val);
        let _ = extract_created_ledger_index(&val, "Escrow");
    }

    if let Ok(text) = std::str::from_utf8(data) {
        let _ = scrub_secret_text(text);
        let _ = validate_loopback_bind_host(text);
    }
});
