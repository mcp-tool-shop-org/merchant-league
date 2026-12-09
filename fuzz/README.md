# Merchant League fuzz targets (`cargo-fuzz`)

Standalone `libfuzzer-sys` fuzz targets exercising Merchant League's untrusted-input boundaries:

- `replay_and_protocol`: Replay format header and payload parsers (`check_replay_format_version_slice`, `SeasonReplayLog::from_json_slice`, `ReplayOutcome::from_json_slice`, `ReplayRecord::from_json_slice`), Club/Eval save snapshot deserialization, exact XRPL IOU milli-unit parsing (`parse_iou_milli_exact`), `drand quicknet` wire verification (`parse_and_verify_drand_wire_json`), and validated ledger header parsing (`parse_validated_ledger_header_json`).
- `market_action_and_bundle`: Seat-facing JSON parsers (`MarketAction`, `SealedOrderBundle`, `SeatIntent`, `IntentHeader`, `WhisperDraftPayload`, `HumanWhatIfRequest`, `AiPreviewRequest`, `SeatObservation`) and commodity display lookup (`lookup_commodity_display`).
- `steward_firewall_and_scrubber`: Secret redaction and seed detection (`scrub_secret_text`, `looks_like_xrpl_family_seed`), XRPL `MemoData` ingress firewall (`MemoFirewall::inspect_tx`), Standing Regent delegated tx validation (`validate_regent_delegated_tx`), ledger index extraction, and loopback bind-host validation (`validate_loopback_bind_host`).

## Running

With `cargo-fuzz` and a nightly toolchain on Linux/macOS:

```bash
cargo +nightly fuzz run replay_and_protocol -- -max_total_time=60
cargo +nightly fuzz run market_action_and_bundle -- -max_total_time=60
cargo +nightly fuzz run steward_firewall_and_scrubber -- -max_total_time=60
```
