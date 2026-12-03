//! Stage A regression tests for `league-relay` (`run_turn` worker panic capture and
//! scratchpad write-failure rollback before `"OK"` call-log billing).

use std::fs;
use std::path::Path;
use std::time::Duration;

use league_relay::relay::{
    CallLogEntry, ResponseFormatConfig, Round, SeatOutcome, TurnConfig, run_turn,
};
use league_relay::seats::SeatFile;
use league_relay::transport::{RawHttpResponse, Transport, TransportError};
use tempfile::TempDir;

struct StageAPanicAndReplyTransport;

impl Transport for StageAPanicAndReplyTransport {
    fn post_chat_completions(
        &self,
        _url: &str,
        body: &str,
        _timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        let reply_json = if body.contains("ALPHA_PROMPT") {
            serde_json::json!({
                "orders": ["stay"],
                "notes": "TRIGGER_COUNT_TOKENS_PANIC"
            })
            .to_string()
        } else {
            serde_json::json!({
                "orders": ["hold"],
                "notes": "clean beta note"
            })
            .to_string()
        };
        let resp = serde_json::json!({
            "id": "mock-stage-a",
            "model": "Qwen/Qwen3-14B",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": reply_json
                }
            }],
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 10,
                "total_tokens": 30
            }
        });
        Ok(RawHttpResponse {
            status: 200,
            body: resp.to_string(),
        })
    }

    fn count_tokens(
        &self,
        _tokenize_url: &str,
        _model: &str,
        text: &str,
        _timeout: Duration,
    ) -> Result<usize, TransportError> {
        if text.contains("TRIGGER_COUNT_TOKENS_PANIC") {
            panic!("count_tokens exploded with sk-or-v1-panictestsecret999");
        }
        Ok(4)
    }
}

fn write_test_to_seat(game_dir: &Path, day: &str, guild: &str, content: &str) {
    let dir = game_dir.join("to-seat");
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir to-seat: {e}"));
    fs::write(dir.join(format!("day-{day}-talk-{guild}.md")), content)
        .unwrap_or_else(|e| panic!("write to-seat: {e}"));
}

#[test]
fn run_turn_captures_worker_panic_and_rolls_back_before_ok_ledger() {
    let tmp = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let wrapper = tmp.path().join("wrapper.md");
    fs::write(&wrapper, "STAGE_A_WRAPPER").unwrap_or_else(|e| panic!("write wrapper: {e}"));

    let seats = SeatFile::from_json_str(
        &serde_json::json!({
            "seats": [
                {
                    "guild": "Alpha",
                    "backend": "local",
                    "base_url": "http://127.0.0.1:8000",
                    "model": "Qwen/Qwen3-14B",
                    "temperature": 0.2,
                    "max_output_tokens": 128,
                    "timeout_secs": 1.0,
                    "max_gpu_secs_per_call": 2.0,
                    "scratchpad": true,
                    "reasoning": {
                        "exclude_from_transcript": true,
                        "chat_template_kwargs": { "enable_thinking": false }
                    }
                },
                {
                    "guild": "Beta",
                    "backend": "local",
                    "base_url": "http://127.0.0.1:8000",
                    "model": "Qwen/Qwen3-14B",
                    "temperature": 0.2,
                    "max_output_tokens": 128,
                    "timeout_secs": 1.0,
                    "max_gpu_secs_per_call": 2.0,
                    "scratchpad": true,
                    "reasoning": {
                        "exclude_from_transcript": true,
                        "chat_template_kwargs": { "enable_thinking": false }
                    }
                }
            ]
        })
        .to_string(),
        None,
    )
    .unwrap_or_else(|e| panic!("seats: {e}"));

    let rf = ResponseFormatConfig::from_json_str(
        &serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["orders", "notes"],
            "properties": {
                "orders": { "type": "array", "items": { "type": "string" } },
                "notes": { "type": "string" }
            }
        })
        .to_string(),
        None,
    )
    .unwrap_or_else(|e| panic!("rf: {e}"));

    // 1. Panic inside `count_tokens` on Alpha does not drop Alpha from `TurnSummary.reports`
    //    and does not stop Beta from delivering cleanly.
    let g_panic = tmp.path().join("g_panic");
    write_test_to_seat(&g_panic, "01", "Alpha", "ALPHA_PROMPT");
    write_test_to_seat(&g_panic, "01", "Beta", "BETA_PROMPT");
    let cfg_panic = TurnConfig::new(
        g_panic,
        "01".to_owned(),
        Round::Talk,
        seats.clone(),
        Some(wrapper.clone()),
        false,
        None,
    )
    .with_cap_gpu_secs(Some(10.0))
    .with_response_format(Some(rf.clone()));

    let summary = run_turn(&cfg_panic, &StageAPanicAndReplyTransport, None)
        .unwrap_or_else(|e| panic!("run_turn panic test: {e}"));
    assert_eq!(summary.reports.len(), 2);
    assert!(!summary.all_clean());
    assert_eq!(summary.reports[0].guild, "Alpha");
    match &summary.reports[0].outcome {
        SeatOutcome::SeatError { detail } => {
            assert!(detail.contains("seat worker panicked"), "detail={detail}");
            assert!(
                !detail.contains("sk-or-v1-panictestsecret999"),
                "secret leaked in panic detail: {detail}"
            );
        }
        other => panic!("expected Alpha SeatError, got {other:?}"),
    }
    assert_eq!(summary.reports[1].guild, "Beta");
    assert!(matches!(
        summary.reports[1].outcome,
        SeatOutcome::Delivered { .. }
    ));

    // 2. Unwritable scratchpad target fails BEFORE committing `"OK"` and rolls back `from-seat/`.
    let g_ro = tmp.path().join("g_readonly_pad");
    write_test_to_seat(&g_ro, "01", "Alpha", "BETA_PROMPT");
    write_test_to_seat(&g_ro, "01", "Beta", "BETA_PROMPT");
    let alpha_pad = g_ro.join("relay").join("seats").join("Alpha.scratchpad.md");
    fs::create_dir_all(alpha_pad.parent().unwrap_or_else(|| panic!("pad parent")))
        .unwrap_or_else(|e| panic!("mkdir seats: {e}"));
    fs::write(&alpha_pad, "PRIOR_SAFE_PAD").unwrap_or_else(|e| panic!("seed pad: {e}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let pad_dir = alpha_pad.parent().unwrap_or_else(|| panic!("pad parent"));
        fs::set_permissions(pad_dir, fs::Permissions::from_mode(0o555))
            .unwrap_or_else(|e| panic!("chmod 0555 pad_dir: {e}"));
    }
    #[cfg(not(unix))]
    {
        let mut ro_perms = fs::metadata(&alpha_pad)
            .unwrap_or_else(|e| panic!("meta pad: {e}"))
            .permissions();
        ro_perms.set_readonly(true);
        fs::set_permissions(&alpha_pad, ro_perms).unwrap_or_else(|e| panic!("set readonly: {e}"));
    }

    let cfg_ro = TurnConfig::new(
        g_ro.clone(),
        "01".to_owned(),
        Round::Talk,
        seats,
        Some(wrapper),
        false,
        None,
    )
    .with_cap_gpu_secs(Some(10.0))
    .with_response_format(Some(rf));
    let ro_summary = run_turn(&cfg_ro, &StageAPanicAndReplyTransport, None)
        .unwrap_or_else(|e| panic!("run_turn readonly test: {e}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(pad_dir) = alpha_pad.parent() {
            let _ = fs::set_permissions(pad_dir, fs::Permissions::from_mode(0o755));
        }
    }
    #[cfg(not(unix))]
    if let Ok(meta) = fs::metadata(&alpha_pad) {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(&alpha_pad, perms);
    }
    assert!(!ro_summary.all_clean());
    assert!(matches!(
        ro_summary.reports[0].outcome,
        SeatOutcome::SeatError { .. }
    ));
    assert!(
        !g_ro.join("from-seat/day-01-talk-Alpha.md").exists(),
        "from-seat file must be rolled back when scratchpad persistence fails"
    );
    assert_eq!(
        fs::read_to_string(&alpha_pad).unwrap_or_default(),
        "PRIOR_SAFE_PAD"
    );
    let calls_raw = fs::read_to_string(g_ro.join("relay/calls.jsonl"))
        .unwrap_or_else(|e| panic!("read calls: {e}"));
    let alpha_entries: Vec<CallLogEntry> = calls_raw
        .lines()
        .filter_map(|l| serde_json::from_str::<CallLogEntry>(l).ok())
        .filter(|e| e.guild == "Alpha")
        .collect();
    assert_eq!(alpha_entries.len(), 1);
    assert_eq!(alpha_entries[0].outcome, "SEAT_OUTPUT_WRITE_FAILED");
    assert!(alpha_entries[0].reply_sha256.is_none());
}
