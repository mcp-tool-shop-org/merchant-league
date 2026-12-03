use super::*;
use tempfile::TempDir;

#[test]
fn validate_structured_reply_enforces_refs_arrays_dependencies_patterns_and_type_arrays() {
    let schema = serde_json::json!({
        "type": "object",
        "additionalProperties": { "type": ["string", "null"] },
        "required": ["items", "tuple"],
        "properties": {
            "items": {
                "type": "array",
                "items": { "$ref": "#/$defs/OrderItem" }
            },
            "tuple": {
                "type": "array",
                "prefixItems": [
                    { "type": "string", "const": "open" },
                    { "$ref": "#/definitions/Qty" }
                ],
                "items": { "type": "boolean" }
            },
            "trigger": { "type": "string" },
            "dep_a": { "type": "string" },
            "dep_b": { "type": "integer" }
        },
        "dependentRequired": {
            "trigger": ["dep_a"]
        },
        "dependentSchemas": {
            "trigger": {
                "required": ["dep_b"]
            }
        },
        "patternProperties": {
            "^meta_[a-z]+$": { "type": "integer" }
        },
        "propertyNames": { "pattern": "^[a-z_]+$" },
        "$defs": {
            "OrderItem": {
                "type": "object",
                "additionalProperties": false,
                "required": ["good"],
                "properties": {
                    "good": { "type": "string" }
                }
            }
        },
        "definitions": {
            "Qty": { "type": "integer" }
        }
    });
    let rf = ResponseFormatConfig::from_json_str(&schema.to_string(), None)
        .unwrap_or_else(|e| panic!("from_json_str: {e}"));

    let valid_reply = serde_json::json!({
        "items": [{ "good": "Raw(0)" }],
        "tuple": ["open", 3, true],
        "trigger": "on",
        "dep_a": "ok",
        "dep_b": 7,
        "meta_tag": 42,
        "extra_note": null
    });
    assert!(validate_structured_reply(&valid_reply.to_string(), &rf).is_ok());

    for bad in [
        // Bad $ref item property type
        serde_json::json!({ "items": [{ "good": 123 }], "tuple": ["open", 1] }),
        // Extra disallowed property inside $ref target
        serde_json::json!({ "items": [{ "good": "x", "extra": 1 }], "tuple": ["open", 1] }),
        // Bad prefixItems[1] ($ref to #/definitions/Qty)
        serde_json::json!({ "items": [], "tuple": ["open", "not_int"] }),
        // Bad trailing items element after prefixItems
        serde_json::json!({ "items": [], "tuple": ["open", 1, "not_bool"] }),
        // Missing dependentRequired property
        serde_json::json!({ "items": [], "tuple": ["open", 1], "trigger": "on", "dep_b": 1 }),
        // Missing dependentSchemas required property
        serde_json::json!({ "items": [], "tuple": ["open", 1], "trigger": "on", "dep_a": "ok" }),
        // patternProperties mismatch
        serde_json::json!({ "items": [], "tuple": ["open", 1], "meta_foo": "not_int" }),
        // propertyNames pattern violation
        serde_json::json!({ "items": [], "tuple": ["open", 1], "BadKey": "ok" }),
        // additionalProperties schema type array violation
        serde_json::json!({ "items": [], "tuple": ["open", 1], "extra_field": 99 }),
    ] {
        assert!(
            validate_structured_reply(&bad.to_string(), &rf).is_err(),
            "invalid reply must fail validation: {bad}"
        );
    }

    // Strict additionalProperties: false without `properties` rejects unknown keys.
    let strict_empty = ResponseFormatConfig::from_json_str(
        &serde_json::json!({ "type": "object", "additionalProperties": false }).to_string(),
        None,
    )
    .unwrap_or_else(|e| panic!("strict_empty: {e}"));
    assert!(validate_structured_reply("{}", &strict_empty).is_ok());
    assert!(validate_structured_reply(r#"{"x":1}"#, &strict_empty).is_err());

    // Cyclic $ref is rejected cleanly without stack overflow, while recursive child $ref works.
    let cyclic_rf = ResponseFormatConfig {
        name: "cyclic".to_owned(),
        strict: Some(true),
        schema: serde_json::json!({
            "$ref": "#/$defs/A",
            "$defs": {
                "A": { "$ref": "#/$defs/B" },
                "B": { "$ref": "#/$defs/A" }
            }
        }),
    };
    let cyc_err = validate_structured_reply("{}", &cyclic_rf)
        .err()
        .unwrap_or_else(|| panic!("cyclic $ref must fail"));
    assert!(cyc_err.contains("cyclic $ref"));

    let recursive_rf = ResponseFormatConfig::from_json_str(
        &serde_json::json!({
            "$ref": "#/$defs/Node",
            "$defs": {
                "Node": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["val"],
                    "properties": {
                        "val": { "type": "integer" },
                        "next": {
                            "type": ["object", "null"],
                            "properties": {
                                "child": { "$ref": "#/$defs/Node" }
                            }
                        }
                    }
                }
            }
        })
        .to_string(),
        None,
    )
    .unwrap_or_else(|e| panic!("recursive_rf: {e}"));
    assert!(
        validate_structured_reply(
            r#"{"val":1,"next":{"child":{"val":2,"next":null}}}"#,
            &recursive_rf
        )
        .is_ok()
    );
    assert!(
        validate_structured_reply(r#"{"val":1,"next":{"child":{"val":"bad"}}}"#, &recursive_rf)
            .is_err()
    );
}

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
        g_panic.clone(),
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
    let alpha_pad = scratchpad_file_path(&g_ro, "Alpha");
    write_text_atomic_synced(&alpha_pad, "PRIOR_SAFE_PAD", None)
        .unwrap_or_else(|e| panic!("seed pad: {e}"));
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
    // Restore permissions before TempDir drops.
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

    // 3. Direct synced transcript append + rollback truncation leaves valid transcript log.
    let tx_path = tmp.path().join("tx_durability.jsonl");
    append_transcript_turn(
        &tx_path,
        "01",
        Round::Talk,
        Some("SYS"),
        "U1",
        "A1",
        None,
        None,
    )
    .unwrap_or_else(|e| panic!("append turn 1: {e}"));
    let len_after_t1 = fs::metadata(&tx_path)
        .unwrap_or_else(|e| panic!("meta t1: {e}"))
        .len();
    append_transcript_turn(&tx_path, "02", Round::Talk, None, "U2", "A2", None, None)
        .unwrap_or_else(|e| panic!("append turn 2: {e}"));
    let loaded_both =
        load_transcript(&tx_path, None).unwrap_or_else(|e| panic!("load 2 turns: {e}"));
    assert_eq!(loaded_both.turns.len(), 2);
    rollback_transcript_to_len(&tx_path, Some(len_after_t1));
    let loaded_one =
        load_transcript(&tx_path, None).unwrap_or_else(|e| panic!("load after rollback: {e}"));
    assert_eq!(loaded_one.turns.len(), 1);
}
