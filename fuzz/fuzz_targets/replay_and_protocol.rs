#![no_main]

use league_core::{
    ClubSaveSnapshot, EvalSaveSnapshot, ReplayOutcome, ReplayRecord, SeasonReplayLog,
    check_replay_format_version_slice,
};
use league_steward::{
    parse_and_verify_drand_wire_json, parse_iou_milli_exact, parse_validated_ledger_header_json,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = check_replay_format_version_slice(data);
    let _ = SeasonReplayLog::from_json_slice(data);
    let _ = ReplayOutcome::from_json_slice(data);
    let _ = ReplayRecord::from_json_slice(data);
    let _ = serde_json::from_slice::<ClubSaveSnapshot>(data);
    let _ = serde_json::from_slice::<EvalSaveSnapshot>(data);

    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(data) {
        let _ = parse_validated_ledger_header_json(&val);
    }

    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_iou_milli_exact(text);
        let _ = parse_and_verify_drand_wire_json(1, text);
    }
});
