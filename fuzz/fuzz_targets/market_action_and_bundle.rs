#![no_main]

use league_seat_types::{
    AiPreviewRequest, HumanWhatIfRequest, IntentHeader, MarketAction, PublicSweepReceipt,
    PublicTableSpec, SealedOrderBundle, SeatIntent, WhisperDraftPayload, lookup_commodity_display,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<MarketAction>(data);
    let _ = serde_json::from_slice::<SealedOrderBundle>(data);
    let _ = serde_json::from_slice::<SeatIntent>(data);
    let _ = serde_json::from_slice::<IntentHeader>(data);
    let _ = serde_json::from_slice::<WhisperDraftPayload>(data);
    let _ = serde_json::from_slice::<HumanWhatIfRequest>(data);
    let _ = serde_json::from_slice::<AiPreviewRequest>(data);
    let _ = serde_json::from_slice::<PublicTableSpec>(data);
    let _ = serde_json::from_slice::<PublicSweepReceipt>(data);

    if let Ok(text) = std::str::from_utf8(data) {
        let _ = lookup_commodity_display(text);
    }
});
