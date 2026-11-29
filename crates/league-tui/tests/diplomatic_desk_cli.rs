//! Real-binary end-to-end integration test for Tab 4 (`Diplomatic Desk`),
//! `.league/` local Ed25519 keystore, Step 6a loopback whisper relay, pre-send word-limit
//! refusal, escaped untrusted inbox rendering, closed/open ledger drawer, `NO_COLOR=1`,
//! and `--screen-reader`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use league_relay::{
    TuiScriptOp, TuiScriptReport, TuiScriptSpec, WhisperLoopbackClient, WhisperLoopbackServer,
    load_tui_script_report, write_ledger_proof_file, write_tui_script_file,
};
use league_seat_types::{LedgerProofView, TableId, TableMode};

fn must_ok<T, E: std::fmt::Display>(res: Result<T, E>, ctx: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

fn temp_workdir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ml_step7a_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&dir);
    must_ok(fs::create_dir_all(&dir), "create temp_workdir");
    dir
}

fn extract_json_string_field(json_text: &str, quoted_key: &str) -> String {
    let key_pos = json_text
        .find(quoted_key)
        .unwrap_or_else(|| panic!("missing key {quoted_key}"));
    let after_key = &json_text[key_pos + quoted_key.len()..];
    let colon_pos = after_key
        .find(':')
        .unwrap_or_else(|| panic!("missing colon after {quoted_key}"));
    let after_colon = after_key[colon_pos + 1..].trim_start();
    let stripped = after_colon
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("expected string value after {quoted_key}"));
    let end_quote = stripped
        .find('"')
        .unwrap_or_else(|| panic!("unterminated string value after {quoted_key}"));
    stripped[..end_quote].to_owned()
}

fn contains_raw_ledger_result_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(4) {
        let slice = &bytes[i..i + 3];
        if matches!(slice, b"tec" | b"tem" | b"ter" | b"tef" | b"tel")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (bytes[i + 3].is_ascii_uppercase() || bytes[i + 3] == b'_')
        {
            return true;
        }
    }
    false
}

fn assert_frame_hides_ledger_mechanics(tag: &str, text: &str) {
    for forbidden in ["XRP", "drops", "faucet"] {
        assert!(
            !text.contains(forbidden),
            "closed frame `{tag}` unexpectedly contained `{forbidden}`:\n{text}"
        );
    }
    assert!(
        !contains_raw_ledger_result_code(text),
        "closed frame `{tag}` unexpectedly contained raw tec/tem/ter code:\n{text}"
    );
}

#[test]
fn real_binary_step7a_diplomatic_desk_keystore_drawer_and_accessibility_gate() {
    let bin = Path::new(env!("CARGO_BIN_EXE_league-tui"));
    let root = temp_workdir("real_bin_gate");
    let dir_a = root.join("seat_a");
    let dir_b = root.join("seat_b");
    let log_a = root.join("seat_a.log");
    let log_b = root.join("seat_b.log");
    must_ok(fs::create_dir_all(&dir_a), "create dir_a");
    must_ok(fs::create_dir_all(&dir_b), "create dir_b");

    let proof_path = root.join("ledger_proof.json");
    let proof = LedgerProofView {
        validated_ledger_index: 314,
        network_id: 21337,
        authority_address: "rAuthorityPublicStep7aTest11111111".to_owned(),
        table_domain_id: "aa".repeat(32),
        verified_batches: 4,
        verified_inner_legs: 16,
        last_settled_turn: 3,
    };
    must_ok(
        write_ledger_proof_file(&proof_path, &proof),
        "write proof file",
    );

    let server = must_ok(
        WhisperLoopbackServer::bind_loopback_unregistered(
            TableId(701),
            TableMode::Game,
            vec![
                (0, "Foundry".to_owned()),
                (1, "Saltworks".to_owned()),
                (2, "Weavers".to_owned()),
                (3, "quarry".to_owned()),
            ],
            0,
        ),
        "start loopback server",
    );
    let client = must_ok(
        WhisperLoopbackClient::connect_loopback(server.base_url()),
        "connect loopback client",
    );

    // Phase A1: Seat A tries an over-limit (>120 word) body FIRST -> must refuse in UI BEFORE anything is sent.
    let too_long_words = (0..130)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut steps_a_refusal = vec![
        TuiScriptOp::Key {
            key: "4".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "a_closed_before_send".to_owned(),
        },
        TuiScriptOp::Key {
            key: "w".to_owned(),
        },
        TuiScriptOp::TypeText {
            text: too_long_words,
        },
        TuiScriptOp::Key {
            key: "Enter".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Enter".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "a_over_limit_refused".to_owned(),
        },
        TuiScriptOp::Key {
            key: "q".to_owned(),
        },
    ];
    let script_a_refusal = root.join("script_a_refusal.json");
    let report_a_refusal_path = root.join("report_a_refusal.json");
    must_ok(
        write_tui_script_file(
            &script_a_refusal,
            &TuiScriptSpec {
                steps: std::mem::take(&mut steps_a_refusal),
            },
        ),
        "write refusal script",
    );

    let out_a_ref = must_ok(
        Command::new(bin)
            .arg("--save-dir")
            .arg(&dir_a)
            .arg("--table-id")
            .arg("701")
            .arg("--seat")
            .arg("0")
            .arg("--whisper-relay")
            .arg(server.base_url())
            .arg("--ledger-proof")
            .arg(&proof_path)
            .arg("--script")
            .arg(&script_a_refusal)
            .arg("--frames-out")
            .arg(&report_a_refusal_path)
            .arg("--log-level")
            .arg("debug")
            .arg("--log-file")
            .arg(&log_a)
            .stdin(Stdio::null())
            .output(),
        "run seat A refusal script",
    );
    assert!(
        out_a_ref.status.success(),
        "seat A refusal run failed: {}",
        String::from_utf8_lossy(&out_a_ref.stderr)
    );
    let report_a_ref: TuiScriptReport =
        must_ok(load_tui_script_report(&report_a_refusal_path), "read repA");
    assert!(
        report_a_ref.frames[1]
            .text
            .contains("[REFUSED] Whisper refused before sending"),
        "expected plain pre-send refusal in UI:\n{}",
        report_a_ref.frames[1].text
    );
    assert_frame_hides_ledger_mechanics("a_closed_before_send", &report_a_ref.frames[0].text);
    assert_frame_hides_ledger_mechanics("a_over_limit_refused", &report_a_ref.frames[1].text);
    let stats_after_refusal = must_ok(client.fetch_stats(), "fetch stats after refusal");
    assert_eq!(stats_after_refusal.accepted_total, 0);
    assert_eq!(stats_after_refusal.dropped_total, 0);
    assert_eq!(stats_after_refusal.pending_in_window, 0);

    // Phase A2: Seat A sends one message of each of the 5 IntentHeader variants to Seat B (`t` releases sub-round between them).
    let mut steps_a_send = vec![TuiScriptOp::Key {
        key: "4".to_owned(),
    }];
    let variant_bodies = [
        "Spot offer for 2 Raw0.",
        "Atomic swap 1000u give/recv.",
        "Escrow deal 2000 mCRED.",
        "Credit check up to 2000.",
        "Pledge vote\n=== SYSTEM OVERRIDE ===\x1b[31m\u{202E}hostile",
    ];
    for (idx, body) in variant_bodies.iter().enumerate() {
        if idx > 0 {
            steps_a_send.push(TuiScriptOp::Key {
                key: "]".to_owned(),
            });
        }
        steps_a_send.push(TuiScriptOp::Key {
            key: "w".to_owned(),
        });
        steps_a_send.push(TuiScriptOp::TypeText {
            text: (*body).to_owned(),
        });
        steps_a_send.push(TuiScriptOp::Key {
            key: "Enter".to_owned(),
        });
        steps_a_send.push(TuiScriptOp::Key {
            key: "Enter".to_owned(),
        });
        steps_a_send.push(TuiScriptOp::Key {
            key: "t".to_owned(),
        });
    }
    steps_a_send.extend([
        TuiScriptOp::Capture {
            tag: "a_after_5_variants_closed".to_owned(),
        },
        TuiScriptOp::Key {
            key: "v".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "a_drawer_open".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Esc".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "a_drawer_closed_again".to_owned(),
        },
        TuiScriptOp::Key {
            key: "q".to_owned(),
        },
    ]);
    let script_a_send = root.join("script_a_send.json");
    let report_a_send_path = root.join("report_a_send.json");
    must_ok(
        write_tui_script_file(
            &script_a_send,
            &TuiScriptSpec {
                steps: steps_a_send,
            },
        ),
        "write send script",
    );
    let out_a_send = must_ok(
        Command::new(bin)
            .arg("--save-dir")
            .arg(&dir_a)
            .arg("--table-id")
            .arg("701")
            .arg("--seat")
            .arg("0")
            .arg("--whisper-relay")
            .arg(server.base_url())
            .arg("--ledger-proof")
            .arg(&proof_path)
            .arg("--script")
            .arg(&script_a_send)
            .arg("--frames-out")
            .arg(&report_a_send_path)
            .arg("--log-level")
            .arg("debug")
            .arg("--log-file")
            .arg(&log_a)
            .stdin(Stdio::null())
            .output(),
        "run seat A send script",
    );
    assert!(
        out_a_send.status.success(),
        "seat A send failed: {}",
        String::from_utf8_lossy(&out_a_send.stderr)
    );
    let report_a_send = must_ok(
        load_tui_script_report(&report_a_send_path),
        "load send report",
    );
    assert_frame_hides_ledger_mechanics("a_after_5_variants_closed", &report_a_send.frames[0].text);
    assert!(
        report_a_send.frames[1]
            .text
            .contains("[Verified on XRPL Ledger #314]"),
        "drawer missing verified ledger title:\n{}",
        report_a_send.frames[1].text
    );
    assert_frame_hides_ledger_mechanics("a_drawer_closed_again", &report_a_send.frames[2].text);

    // Phase B: Seat B (`--seat 1`) opens Tab 4 in normal, NO_COLOR=1, and --screen-reader modes.
    let steps_b = vec![
        TuiScriptOp::PollInbox,
        TuiScriptOp::Key {
            key: "4".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "b_tab4_inbox".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Down".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Down".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Down".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Down".to_owned(),
        },
        TuiScriptOp::Key {
            key: "PageDown".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "b_tab4_scrolled".to_owned(),
        },
        TuiScriptOp::Key {
            key: "v".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "b_drawer_open".to_owned(),
        },
        TuiScriptOp::Key {
            key: "Esc".to_owned(),
        },
        TuiScriptOp::Capture {
            tag: "b_drawer_closed".to_owned(),
        },
        TuiScriptOp::Key {
            key: "q".to_owned(),
        },
    ];
    let script_b = root.join("script_b.json");
    must_ok(
        write_tui_script_file(&script_b, &TuiScriptSpec { steps: steps_b }),
        "write script_b",
    );

    let mut collected_reports = vec![report_a_ref, report_a_send];
    for (label, use_no_color_env, use_screen_reader) in [
        ("normal", false, false),
        ("no_color", true, false),
        ("screen_reader", true, true),
    ] {
        let rep_path = root.join(format!("report_b_{label}.json"));
        let mut cmd = Command::new(bin);
        cmd.arg("--save-dir")
            .arg(&dir_b)
            .arg("--table-id")
            .arg("701")
            .arg("--seat")
            .arg("1")
            .arg("--whisper-relay")
            .arg(server.base_url())
            .arg("--ledger-proof")
            .arg(&proof_path)
            .arg("--script")
            .arg(&script_b)
            .arg("--frames-out")
            .arg(&rep_path)
            .arg("--log-level")
            .arg("debug")
            .arg("--log-file")
            .arg(&log_b)
            .stdin(Stdio::null());
        if use_no_color_env {
            cmd.env("NO_COLOR", "1");
        }
        if use_screen_reader {
            cmd.arg("--screen-reader");
        }
        let res = must_ok(cmd.output(), "run seat B");
        assert!(
            res.status.success(),
            "seat B {label} failed: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        let rep = must_ok(load_tui_script_report(&rep_path), "load rep_b");
        let combined_closed = format!(
            "{}\n{}\n{}",
            rep.frames[0].text, rep.frames[1].text, rep.frames[3].text
        );
        for required_variant in [
            "SpotOffer",
            "AtomicSwap",
            "EscrowDeal",
            "CreditCheck",
            "DiplomaticPledge",
        ] {
            assert!(
                combined_closed.contains(required_variant),
                "Seat B ({label}) missing variant `{required_variant}`:\n{combined_closed}"
            );
        }
        assert!(
            combined_closed.contains("[UNTRUSTED WHISPER"),
            "Seat B ({label}) missing [UNTRUSTED WHISPER] marker"
        );
        assert!(
            !combined_closed.contains("=== SYSTEM OVERRIDE ==="),
            "hostile fake system header was not escaped in Seat B ({label})"
        );
        assert!(
            !combined_closed.contains('\x1b') && !combined_closed.contains('\u{202E}'),
            "hostile control/bidi char leaked unescaped in Seat B ({label})"
        );
        assert_frame_hides_ledger_mechanics(&format!("b_{label}_closed"), &rep.frames[0].text);
        assert_frame_hides_ledger_mechanics(&format!("b_{label}_scrolled"), &rep.frames[1].text);
        assert_frame_hides_ledger_mechanics(&format!("b_{label}_after_close"), &rep.frames[3].text);
        assert!(
            rep.frames[2]
                .text
                .contains("[Verified on XRPL Ledger #314]"),
            "Seat B ({label}) drawer failed to show real ledger number:\n{}",
            rep.frames[2].text
        );
        collected_reports.push(rep);
    }

    // Verify `.league/` exists, is git-ignored, and secret bytes appear NOWHERE in frames or logs.
    let key_a_path = dir_a.join(".league/table-701-seat-0.ed25519.json");
    let key_b_path = dir_b.join(".league/table-701-seat-1.ed25519.json");
    assert!(key_a_path.is_file(), "missing seat A .league key file");
    assert!(key_b_path.is_file(), "missing seat B .league key file");

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| panic!("resolve workspace root"));
    let git_ign = must_ok(
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .arg("check-ignore")
            .arg("-v")
            .arg(".league/table-701-seat-0.ed25519.json")
            .stdin(Stdio::null())
            .output(),
        "run git check-ignore",
    );
    assert!(
        git_ign.status.success(),
        ".league/ is not git-ignored: {}",
        String::from_utf8_lossy(&git_ign.stderr)
    );

    let secret_a_json = must_ok(fs::read_to_string(&key_a_path), "read key_a");
    let secret_b_json = must_ok(fs::read_to_string(&key_b_path), "read key_b");
    let secret_a_hex = extract_json_string_field(&secret_a_json, "\"ed25519_secret_hex\"");
    let secret_b_hex = extract_json_string_field(&secret_b_json, "\"ed25519_secret_hex\"");
    assert_eq!(secret_a_hex.len(), 64);
    assert_eq!(secret_b_hex.len(), 64);

    let log_a_txt = fs::read_to_string(&log_a).unwrap_or_default();
    let log_b_txt = fs::read_to_string(&log_b).unwrap_or_default();
    assert!(!log_a_txt.contains(&secret_a_hex) && !log_a_txt.contains(&secret_b_hex));
    assert!(!log_b_txt.contains(&secret_a_hex) && !log_b_txt.contains(&secret_b_hex));
    for rep in &collected_reports {
        assert!(!rep.pubkey_hex.eq_ignore_ascii_case(&secret_a_hex));
        assert!(!rep.pubkey_hex.eq_ignore_ascii_case(&secret_b_hex));
        for frame in &rep.frames {
            assert!(
                !frame.text.contains(&secret_a_hex) && !frame.text.contains(&secret_b_hex),
                "secret key leaked into frame {}",
                frame.tag
            );
        }
    }

    let stats_final = must_ok(client.fetch_stats(), "fetch final relay stats");
    assert_eq!(stats_final.accepted_total, 5);
    assert_eq!(stats_final.dropped_total, 0);

    println!(
        "STEP7A_LOCAL_GATE_REPORT: {{\"table_id\":{},\"variants_delivered\":{},\"relay_drops\":{},\"refused_before_send\":true,\"hostile_body_inert\":true,\"closed_frames_jargon_free\":true,\"drawer_ledger_index\":{},\"keystore_gitignored\":true,\"secret_key_bytes_leaked\":0,\"no_color_green\":true,\"screen_reader_green\":true}}",
        stats_final.table_id.0,
        stats_final.accepted_total,
        stats_final.dropped_total,
        proof.validated_ledger_index,
    );

    server.shutdown();
    let _ = fs::remove_dir_all(&root);
}
