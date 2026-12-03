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

#[test]
fn remote_ai_join_retries_transient_poll_errors_and_surfaces_non_retryable_errors() {
    use league_core::{Seat, SeatIdentity, TableId, TableSpec, TurnEngine, TurnPhase};
    use league_relay::cli::{EXIT_OK, EXIT_USER_ERROR, execute_cli};
    use league_relay::{
        RemoteTableInfo, encode_remote_snapshot_json, encode_remote_table_info_json,
    };
    use league_seat_types::{
        DEALT_MANDATE_COMMIT_SENTINEL, EndOfSeasonData, FinalScoreboard, LedgerProofView,
        RemoteSeatObservationEnvelope, RemoteTableSnapshot, ReplayExportState, TableMode,
        TranscriptExportState, Turn, TurnClockDisplay, TurnPacePreset, WhisperInboxSnapshot,
    };
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    };

    let tmp = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let save_ok = tmp.path().join("save_ok");
    let save_err = tmp.path().join("save_err");
    fs::create_dir_all(&save_ok).unwrap_or_else(|e| panic!("mkdir save_ok: {e}"));
    fs::create_dir_all(&save_err).unwrap_or_else(|e| panic!("mkdir save_err: {e}"));

    let tid = TableId(771);
    let info = RemoteTableInfo {
        table_id: tid,
        mode: TableMode::Game,
        seat_count: 4,
        preset: TurnPacePreset::SeasonMode,
        clock_scale: 1,
        turn: 1,
        phase: TurnPhase::TalkAndMarket,
        seat_identities: vec![
            SeatIdentity::Human,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
        ],
        initial_seat_identities: vec![
            SeatIdentity::Human,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
        ],
    };
    let spec = TableSpec::standard_chiral_ring(tid, 4, 7).unwrap_or_else(|e| panic!("spec: {e}"));
    let engine = TurnEngine::new(spec).unwrap_or_else(|e| panic!("engine: {e}"));
    let obs1 = engine
        .observe_seat(Seat(1))
        .unwrap_or_else(|e| panic!("observe_seat: {e}"));
    let env1 = RemoteSeatObservationEnvelope {
        preview: obs1.to_public_preview_state(),
        public_forecasts: obs1.public_forecasts.clone(),
        auditor_hints: obs1.auditor_hints().to_vec(),
        public_receipts: obs1.public_receipts.clone(),
        mandate_commitment: DEALT_MANDATE_COMMIT_SENTINEL,
        own_mandate: None,
        own_mandate_salt_hex: None,
    };
    let base_snap = RemoteTableSnapshot {
        table_id: tid,
        seat: 1,
        seat_identity: SeatIdentity::AiSyndicate,
        preset: TurnPacePreset::SeasonMode,
        clock_scale: 1,
        clock: TurnClockDisplay::timed(43_200, 43_200),
        seat_submitted_this_turn: false,
        submitted_seat_count: 0,
        early_advanced_turns: Vec::new(),
        regent_timeout_turns: Vec::new(),
        ledger_proof: LedgerProofView::default(),
        whisper_inbox: WhisperInboxSnapshot::default(),
        commodities: None,
        observation: Some(env1),
        end_of_season: None,
    };
    let mut submitted_snap = base_snap.clone();
    submitted_snap.seat_submitted_this_turn = true;
    let eos_snap = RemoteTableSnapshot {
        observation: None,
        seat_submitted_this_turn: true,
        end_of_season: Some(EndOfSeasonData {
            table_id: tid,
            closed_turn: Turn(32),
            scoreboard: FinalScoreboard {
                table_id: tid,
                closed_turn: 32,
                standings: Vec::new(),
            },
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        }),
        ..base_snap.clone()
    };

    let info_bytes = encode_remote_table_info_json(&info).unwrap_or_default();
    let base_bytes = encode_remote_snapshot_json(&base_snap).unwrap_or_default();
    let sub_bytes = encode_remote_snapshot_json(&submitted_snap).unwrap_or_default();
    let eos_bytes = encode_remote_snapshot_json(&eos_snap).unwrap_or_default();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = listener
        .local_addr()
        .unwrap_or_else(|e| panic!("addr: {e}"));
    listener
        .set_nonblocking(true)
        .unwrap_or_else(|e| panic!("nonblocking: {e}"));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let state_hits = Arc::new(AtomicUsize::new(0));
    let state_hits_bg = Arc::clone(&state_hits);
    let fail_fast_403 = Arc::new(AtomicBool::new(false));
    let fail_fast_bg = Arc::clone(&fail_fast_403);

    let th = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut rdr = BufReader::new(&s);
                    let mut req_line = String::new();
                    if rdr.read_line(&mut req_line).is_err() {
                        continue;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let mut cl = 0usize;
                    loop {
                        let mut l = String::new();
                        if rdr.read_line(&mut l).is_err() || l.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = l.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if cl > 0 {
                        let mut buf = vec![0u8; cl];
                        let _ = rdr.read_exact(&mut buf);
                    }
                    if path == "/v1/state/1" {
                        let n = state_hits_bg.fetch_add(1, AtomicOrdering::SeqCst);
                        if fail_fast_bg.load(AtomicOrdering::SeqCst) {
                            let body = br#"{"error":"seat revoked"}"#;
                            let hdr = format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes());
                            let _ = s.write_all(body);
                            let _ = s.flush();
                            let _ = s.shutdown(std::net::Shutdown::Write);
                            continue;
                        }
                        if n == 0 {
                            drop(s);
                            continue;
                        }
                        if n == 1 {
                            let body = br#"{"error":"temporary 503 outage"}"#;
                            let hdr = format!(
                                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes());
                            let _ = s.write_all(body);
                            let _ = s.flush();
                            let _ = s.shutdown(std::net::Shutdown::Write);
                            continue;
                        }
                    }
                    let (status, reason, body): (u16, &str, &[u8]) = match path.as_str() {
                        "/v1/table-info" => (200, "OK", &info_bytes),
                        "/v1/join" => (200, "OK", &base_bytes),
                        "/v1/whisper/submit" => (
                            422,
                            "Unprocessable Entity",
                            br#"{"error":"intro rejected"}"#,
                        ),
                        "/v1/submit-turn" => (200, "OK", &sub_bytes),
                        "/v1/state/1" => (200, "OK", &eos_bytes),
                        _ => (404, "Not Found", b"{}"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(body);
                    let _ = s.flush();
                    let _ = s.shutdown(std::net::Shutdown::Write);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let url = format!("http://{addr}");
    let mut out_ok = Vec::new();
    let mut err_ok = Vec::new();
    let code_ok = execute_cli(
        [
            "--join",
            &url,
            "--seat",
            "1",
            "--save-dir",
            &save_ok.to_string_lossy(),
            "--verbose",
        ],
        |_| None,
        &mut out_ok,
        &mut err_ok,
    );
    assert_eq!(code_ok, EXIT_OK);
    let out_str = String::from_utf8_lossy(&out_ok);
    let err_str = String::from_utf8_lossy(&err_ok);
    assert!(out_str.contains("REMOTE_JOIN_OK"), "stdout={out_str}");
    assert!(err_str.contains("remote_join progress"), "stderr={err_str}");
    assert!(
        err_str.contains("remote_join intro_whisper_failed"),
        "stderr={err_str}"
    );
    assert!(
        err_str.contains("remote_join fetch_state_retry"),
        "stderr={err_str}"
    );
    assert!(
        err_str.contains("remote_join fetch_state_recovered"),
        "stderr={err_str}"
    );
    assert!(
        err_str.contains("remote_join completed"),
        "stderr={err_str}"
    );
    assert_eq!(state_hits.load(AtomicOrdering::SeqCst), 3);

    fail_fast_403.store(true, AtomicOrdering::SeqCst);
    state_hits.store(0, AtomicOrdering::SeqCst);
    let mut out_fail = Vec::new();
    let mut err_fail = Vec::new();
    let code_fail = execute_cli(
        [
            "--join",
            &url,
            "--seat",
            "1",
            "--save-dir",
            &save_err.to_string_lossy(),
            "--verbose",
        ],
        |_| None,
        &mut out_fail,
        &mut err_fail,
    );
    assert_eq!(code_fail, EXIT_USER_ERROR);
    assert_eq!(state_hits.load(AtomicOrdering::SeqCst), 1);
    let err_fail_str = String::from_utf8_lossy(&err_fail);
    assert!(!err_fail_str.contains("fetch_state_retry"));

    stop.store(true, AtomicOrdering::SeqCst);
    let _ = th.join();
}

struct MockEmcOkTransport;

impl Transport for MockEmcOkTransport {
    fn post_chat_completions(
        &self,
        _url: &str,
        body: &str,
        _timeout: Duration,
    ) -> Result<RawHttpResponse, TransportError> {
        let marker = if body.contains("ALPHA_EMC_") {
            "ALPHA_EMC_REPLY"
        } else {
            "BETA_EMC_REPLY"
        };
        let resp = serde_json::json!({
            "id": "mock-emc",
            "model": "Qwen/Qwen3-14B",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": marker
                }
            }],
            "usage": {
                "prompt_tokens": 16,
                "completion_tokens": 8,
                "total_tokens": 24
            }
        });
        Ok(RawHttpResponse {
            status: 200,
            body: resp.to_string(),
        })
    }
}

#[test]
fn run_turn_emc_compacts_atomically_and_surfaces_unwritable_sidecar_error() {
    use league_relay::MemoryMode;

    let tmp = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let wrapper = tmp.path().join("wrapper.md");
    fs::write(&wrapper, "EMC_TEST_WRAPPER").unwrap_or_else(|e| panic!("write wrapper: {e}"));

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
                    "scratchpad": false,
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
                    "scratchpad": false,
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

    let game_dir = tmp.path().join("emc_game");
    for day_num in 1..=7u8 {
        let day = format!("{day_num:02}");
        write_test_to_seat(&game_dir, &day, "Alpha", &format!("ALPHA_EMC_{day}"));
        write_test_to_seat(&game_dir, &day, "Beta", &format!("BETA_EMC_{day}"));
        let cfg = TurnConfig::new(
            game_dir.clone(),
            day,
            Round::Talk,
            seats.clone(),
            (day_num == 1).then(|| wrapper.clone()),
            false,
            None,
        )
        .with_memory_mode(MemoryMode::Emc)
        .with_cap_gpu_secs(Some(50.0));
        let sum = run_turn(&cfg, &MockEmcOkTransport, None)
            .unwrap_or_else(|e| panic!("EMC turn {day_num}: {e}"));
        assert!(sum.all_clean(), "turn {day_num} must succeed cleanly");
    }

    let alpha_emc = game_dir.join("relay").join("seats").join("Alpha.emc.md");
    let beta_emc = game_dir.join("relay").join("seats").join("Beta.emc.md");
    let prior_alpha =
        fs::read_to_string(&alpha_emc).unwrap_or_else(|e| panic!("read Alpha.emc.md: {e}"));
    assert!(prior_alpha.contains("ALPHA_EMC_REPLY"));
    assert!(
        fs::read_to_string(&beta_emc)
            .unwrap_or_else(|e| panic!("read Beta.emc.md: {e}"))
            .contains("BETA_EMC_REPLY")
    );

    // Mark Alpha.emc.md read-only so atomic write fails closed before billing Alpha,
    // preserves prior Alpha.emc.md content untouched, and leaves Beta healthy.
    let mut ro_perms = fs::metadata(&alpha_emc)
        .unwrap_or_else(|e| panic!("meta Alpha.emc.md: {e}"))
        .permissions();
    ro_perms.set_readonly(true);
    fs::set_permissions(&alpha_emc, ro_perms).unwrap_or_else(|e| panic!("chmod ro: {e}"));

    write_test_to_seat(&game_dir, "08", "Alpha", "ALPHA_EMC_08");
    write_test_to_seat(&game_dir, "08", "Beta", "BETA_EMC_08");
    let cfg_ro = TurnConfig::new(
        game_dir.clone(),
        "08".to_owned(),
        Round::Talk,
        seats,
        None,
        false,
        None,
    )
    .with_memory_mode(MemoryMode::Emc)
    .with_cap_gpu_secs(Some(50.0));
    let sum_ro = run_turn(&cfg_ro, &MockEmcOkTransport, None)
        .unwrap_or_else(|e| panic!("run_turn on unwritable emc.md: {e}"));

    if let Ok(meta) = fs::metadata(&alpha_emc) {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(&alpha_emc, perms);
    }

    assert!(!sum_ro.all_clean());
    assert_eq!(sum_ro.reports[0].guild, "Alpha");
    match &sum_ro.reports[0].outcome {
        SeatOutcome::SeatError { detail } => {
            assert!(
                detail.contains("read-only") || detail.contains("Alpha.emc.md"),
                "unexpected error detail: {detail}"
            );
        }
        other => panic!("expected Alpha SeatError on unwritable Alpha.emc.md, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&alpha_emc).unwrap_or_default(),
        prior_alpha
    );
    assert!(matches!(
        sum_ro.reports[1].outcome,
        SeatOutcome::Delivered { .. }
    ));
}

#[test]
fn remote_ai_join_retries_all_idempotent_rpcs_and_exports_verified_replay() {
    use league_core::{Seat, SeatIdentity, TableId, TableSpec, TurnEngine, TurnPhase};
    use league_relay::cli::{EXIT_OK, EXIT_RUNTIME_ERROR, execute_cli};
    use league_relay::{
        RemoteTableInfo, encode_remote_snapshot_json, encode_remote_table_info_json,
    };
    use league_seat_types::{
        DEALT_MANDATE_COMMIT_SENTINEL, EndOfSeasonData, FinalScoreboard, LedgerProofView,
        RemoteSeatObservationEnvelope, RemoteTableSnapshot, ReplayExportState, TableMode,
        TranscriptExportState, Turn, TurnClockDisplay, TurnPacePreset, WhisperInboxSnapshot,
    };
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering as AtomicOrdering},
    };

    let tmp = TempDir::new().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let save_ok = tmp.path().join("save_ok");
    let save_bad_sb = tmp.path().join("save_bad_sb");
    let save_corrupt = tmp.path().join("save_corrupt");
    for d in [&save_ok, &save_bad_sb, &save_corrupt] {
        fs::create_dir_all(d).unwrap_or_else(|e| panic!("mkdir: {e}"));
    }

    let tid = TableId(772);
    let info = RemoteTableInfo {
        table_id: tid,
        mode: TableMode::Game,
        seat_count: 4,
        preset: TurnPacePreset::SeasonMode,
        clock_scale: 1,
        turn: 1,
        phase: TurnPhase::TalkAndMarket,
        seat_identities: vec![
            SeatIdentity::Human,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
        ],
        initial_seat_identities: vec![
            SeatIdentity::Human,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
            SeatIdentity::AiSyndicate,
        ],
    };
    let spec = TableSpec::standard_chiral_ring(tid, 4, 7).unwrap_or_else(|e| panic!("spec: {e}"));
    let engine = TurnEngine::new(spec).unwrap_or_else(|e| panic!("engine: {e}"));
    let obs1 = engine
        .observe_seat(Seat(1))
        .unwrap_or_else(|e| panic!("observe_seat: {e}"));
    let env1 = RemoteSeatObservationEnvelope {
        preview: obs1.to_public_preview_state(),
        public_forecasts: obs1.public_forecasts.clone(),
        auditor_hints: obs1.auditor_hints().to_vec(),
        public_receipts: obs1.public_receipts.clone(),
        mandate_commitment: DEALT_MANDATE_COMMIT_SENTINEL,
        own_mandate: None,
        own_mandate_salt_hex: None,
    };
    let base_snap = RemoteTableSnapshot {
        table_id: tid,
        seat: 1,
        seat_identity: SeatIdentity::AiSyndicate,
        preset: TurnPacePreset::SeasonMode,
        clock_scale: 1,
        clock: TurnClockDisplay::timed(43_200, 43_200),
        seat_submitted_this_turn: false,
        submitted_seat_count: 0,
        early_advanced_turns: Vec::new(),
        regent_timeout_turns: Vec::new(),
        ledger_proof: LedgerProofView::default(),
        whisper_inbox: WhisperInboxSnapshot::default(),
        commodities: None,
        observation: Some(env1),
        end_of_season: None,
    };
    let mut submitted_snap = base_snap.clone();
    submitted_snap.seat_submitted_this_turn = true;
    let eos_sb = FinalScoreboard {
        table_id: tid,
        closed_turn: 32,
        standings: Vec::new(),
    };
    let eos_snap = RemoteTableSnapshot {
        observation: None,
        seat_submitted_this_turn: true,
        end_of_season: Some(EndOfSeasonData {
            table_id: tid,
            closed_turn: Turn(32),
            scoreboard: eos_sb.clone(),
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        }),
        ..base_snap.clone()
    };

    let info_bytes = encode_remote_table_info_json(&info).unwrap_or_default();
    let base_bytes = encode_remote_snapshot_json(&base_snap).unwrap_or_default();
    let sub_bytes = encode_remote_snapshot_json(&submitted_snap).unwrap_or_default();
    let eos_bytes = encode_remote_snapshot_json(&eos_snap).unwrap_or_default();
    let turns_json: Vec<serde_json::Value> = (1..=32u8)
        .map(|t| serde_json::json!({ "turn": t }))
        .collect();
    let valid_replay_bytes = serde_json::to_vec(&serde_json::json!({
        "format_version": 1,
        "spec": {
            "table_id": tid,
            "mode": TableMode::Game,
            "seat_count": 4,
            "seats": [{}, {}, {}, {}]
        },
        "mode": TableMode::Game,
        "seed": 7,
        "beacon_mode": "ExternalDrand",
        "eval_vrf_pubkey": serde_json::Value::Null,
        "sealed_mandate_deal": {},
        "mandate_commits": [null, null, null, null],
        "turns": turns_json,
        "mandate_reveals": [null, null, null, null],
        "scoreboard": eos_sb
    }))
    .unwrap_or_default();
    let diverged_replay_bytes = serde_json::to_vec(&serde_json::json!({
        "format_version": 1,
        "spec": {
            "table_id": tid,
            "mode": TableMode::Game,
            "seat_count": 4,
            "seats": [{}, {}, {}, {}]
        },
        "mode": TableMode::Game,
        "seed": 7,
        "beacon_mode": "ExternalDrand",
        "eval_vrf_pubkey": serde_json::Value::Null,
        "sealed_mandate_deal": {},
        "mandate_commits": [null, null, null, null],
        "turns": turns_json,
        "mandate_reveals": [null, null, null, null],
        "scoreboard": {
            "table_id": tid,
            "closed_turn": 24,
            "standings": []
        }
    }))
    .unwrap_or_default();
    let corrupt_replay_bytes = b"{not-valid-replay".to_vec();
    let transcript_src_bytes = serde_json::to_vec(&serde_json::json!({
        "table_id": tid,
        "perspective_seat": 1,
        "entries": []
    }))
    .unwrap_or_default();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = listener
        .local_addr()
        .unwrap_or_else(|e| panic!("addr: {e}"));
    listener
        .set_nonblocking(true)
        .unwrap_or_else(|e| panic!("nonblocking: {e}"));

    let replay_mode = Arc::new(AtomicU8::new(0));
    let replay_mode_bg = Arc::clone(&replay_mode);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let info_hits = Arc::new(AtomicUsize::new(0));
    let join_hits = Arc::new(AtomicUsize::new(0));
    let state_hits = Arc::new(AtomicUsize::new(0));
    let submit_hits = Arc::new(AtomicUsize::new(0));
    let replay_hits = Arc::new(AtomicUsize::new(0));
    let tx_hits = Arc::new(AtomicUsize::new(0));

    let info_hits_bg = Arc::clone(&info_hits);
    let join_hits_bg = Arc::clone(&join_hits);
    let state_hits_bg = Arc::clone(&state_hits);
    let submit_hits_bg = Arc::clone(&submit_hits);
    let replay_hits_bg = Arc::clone(&replay_hits);
    let tx_hits_bg = Arc::clone(&tx_hits);

    let valid_replay_bg = valid_replay_bytes.clone();
    let th = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut rdr = BufReader::new(&s);
                    let mut req_line = String::new();
                    if rdr.read_line(&mut req_line).is_err() {
                        continue;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let mut cl = 0usize;
                    loop {
                        let mut l = String::new();
                        if rdr.read_line(&mut l).is_err() || l.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = l.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if cl > 0 {
                        let mut buf = vec![0u8; cl];
                        let _ = rdr.read_exact(&mut buf);
                    }

                    let send_503 = match path.as_str() {
                        "/v1/table-info" => info_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0,
                        "/v1/join" => {
                            if join_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                                drop(s);
                                continue;
                            }
                            false
                        }
                        "/v1/state/1" => state_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0,
                        "/v1/submit-turn" => {
                            submit_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0
                        }
                        "/v1/replay-bytes" => {
                            replay_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0
                                && replay_mode_bg.load(AtomicOrdering::SeqCst) == 0
                        }
                        "/v1/transcript-source/1" => {
                            tx_hits_bg.fetch_add(1, AtomicOrdering::SeqCst) == 0
                        }
                        _ => false,
                    };
                    if send_503 {
                        let body = br#"{"error":"temporary 503 outage"}"#;
                        let hdr = format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(body);
                        let _ = s.flush();
                        let _ = s.shutdown(std::net::Shutdown::Write);
                        continue;
                    }

                    let (status, reason, body): (u16, &str, &[u8]) = match path.as_str() {
                        "/v1/table-info" => (200, "OK", &info_bytes),
                        "/v1/join" => (200, "OK", &base_bytes),
                        "/v1/whisper/submit" => (200, "OK", br#"{"accepted":true}"#),
                        "/v1/submit-turn" => (200, "OK", &sub_bytes),
                        "/v1/state/1" => (200, "OK", &eos_bytes),
                        "/v1/replay-bytes" => match replay_mode_bg.load(AtomicOrdering::SeqCst) {
                            0 => (200, "OK", &valid_replay_bg),
                            1 => (200, "OK", &diverged_replay_bytes),
                            _ => (200, "OK", &corrupt_replay_bytes),
                        },
                        "/v1/transcript-source/1" => (200, "OK", &transcript_src_bytes),
                        _ => (404, "Not Found", b"{}"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(body);
                    let _ = s.flush();
                    let _ = s.shutdown(std::net::Shutdown::Write);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let url = format!("http://{addr}");
    let mut out_ok = Vec::new();
    let mut err_ok = Vec::new();
    let code_ok = execute_cli(
        [
            "--join",
            &url,
            "--seat",
            "1",
            "--save-dir",
            &save_ok.to_string_lossy(),
            "--export-replay",
            "--export-transcript",
            "--verbose",
        ],
        |_| None,
        &mut out_ok,
        &mut err_ok,
    );
    assert_eq!(code_ok, EXIT_OK);
    let out_str = String::from_utf8_lossy(&out_ok);
    let err_str = String::from_utf8_lossy(&err_ok);
    assert!(out_str.contains("REMOTE_JOIN_OK"), "stdout={out_str}");
    assert!(out_str.contains("game-772.replay.json"), "stdout={out_str}");
    for tag in [
        "fetch_table_info_retry",
        "fetch_table_info_recovered",
        "join_seat_retry",
        "join_seat_recovered",
        "submit_turn_bundle_retry",
        "submit_turn_bundle_recovered",
        "fetch_state_retry",
        "fetch_state_recovered",
        "fetch_replay_bytes_retry",
        "fetch_replay_bytes_recovered",
        "fetch_transcript_source_retry",
        "fetch_transcript_source_recovered",
    ] {
        assert!(
            err_str.contains(tag),
            "missing `{tag}` in stderr:\n{err_str}"
        );
    }
    let exported_replay = save_ok.join("game-772.replay.json");
    assert_eq!(
        fs::read(&exported_replay).unwrap_or_default(),
        valid_replay_bytes
    );
    assert!(save_ok.join("game-772-seat-1.transcript.json").exists());

    for (mode, save_dir, name) in [
        (1u8, &save_bad_sb, "diverged.replay.json"),
        (2u8, &save_corrupt, "corrupt.replay.json"),
    ] {
        replay_mode.store(mode, AtomicOrdering::SeqCst);
        let target_file = save_dir.join(name);
        let export_arg = format!("--export-replay={}", target_file.display());
        let mut out_bad = Vec::new();
        let mut err_bad = Vec::new();
        let code_bad = execute_cli(
            [
                "--join",
                &url,
                "--seat",
                "1",
                "--save-dir",
                &save_dir.to_string_lossy(),
                &export_arg,
            ],
            |_| None,
            &mut out_bad,
            &mut err_bad,
        );
        assert_eq!(code_bad, EXIT_RUNTIME_ERROR, "mode={mode}");
        assert!(
            !target_file.exists(),
            "mode={mode} must refuse before writing {}",
            target_file.display()
        );
    }

    stop.store(true, AtomicOrdering::SeqCst);
    let _ = th.join();
}
