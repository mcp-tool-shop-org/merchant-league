//! Wave 2 Card 3 acceptance tests (`league-gen` + `league-core`):
//! - `ring_table_to_table_spec` bridge (`TableMode::Club`, `SeedPool::Dev`, `is_reserved_test_seed`
//!   refusal, default human `RegentDoctrine`, `GENERATOR_VERSION = "league-gen/v2.5.0"`, dynamic
//!   shocks);
//! - Exhaustive `61`-code `CommodityCatalog` + `CRED` checks and copy-gate word hygiene;
//! - `ToStructuredError` contracts across `RecordedLayoutSeedError`, `FeasibilityError`, `GenError`,
//!   and `LpError` (with `sealed`-seed SHA-256 redaction);
//! - Headless `ClubBot` + `ClubHost` seasons of `24..=32` turns across `N in 4..=6` `dev` seeds
//!   finishing with `0` refused actions, `held_enough_but_short_turns == []`, and
//!   `replay_season_with_state_predicates` bit-identity under `TableMode::Club`.

use std::collections::{BTreeMap, BTreeSet};

use league_core::{
    AiPreviewRequest, AssetId, ClubBot, ClubHost, CounterpartyAssumptions,
    DEFAULT_CLUB_HUMAN_REGENT_DOCTRINE, HARD_TURN_CAP, HumanWhatIfRequest, OrderReveal,
    PreviewTieMode, RESERVED_TEST_LAYOUT_SEEDS, RevealSalt, SealedEvalSeed, SealedOrderBundle,
    SeasonReplayLog, Seat, SeatIdentity, TableId, TableMode, ToStructuredError as _, TurnPhase,
    UNIT_SCALE, Units, compute_season_metrics, preview_seat_bundle, preview_what_if,
    replay_club_season, replay_season_with_state_predicates, scrub_secret_text,
};
use league_gen::{
    ALLOWED_COMMODITY_GLOSSARY, CommodityCatalog, CurrencyCode, FeasibilityError,
    GENERATOR_VERSION, GenError, GeneratorConfig, LpError, NUMERAIRE_DISPLAY_LABEL,
    NUMERAIRE_PLAIN_LABEL, RecordedLayoutSeedError, SeatCount, SeedPool, TablePurpose,
    TableSetupOptions, default_projects_for_seats, generate_ring_table_for_setup,
    is_reserved_test_seed, ring_table_to_table_spec,
    ring_table_to_table_spec_with_explicit_entropy, sealed_seed_sha256, seed_pool,
};

fn must_ok<T, E: std::fmt::Display>(res: Result<T, E>, ctx: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

fn must_err<T, E>(res: Result<T, E>, ctx: &str) -> E {
    match res {
        Ok(_) => panic!("{ctx}: expected Err"),
        Err(err) => err,
    }
}

fn dev_table_for_seat_count(
    seat_count: SeatCount,
    start_seed: u64,
) -> (u64, league_gen::RingTable) {
    let cfg = GeneratorConfig {
        seat_count: Some(seat_count),
        ..GeneratorConfig::default()
    };
    let opts = TableSetupOptions {
        purpose: TablePurpose::Dev,
        training_logged: false,
    };
    for seed in start_seed..1_000 {
        if is_reserved_test_seed(seed) || seed_pool(seed) != SeedPool::Dev {
            continue;
        }
        if let Ok((checked, _, _)) = generate_ring_table_for_setup(seed, opts, &cfg)
            && let Some(table) = checked.into_clear_table()
        {
            return (seed, table);
        }
    }
    panic!(
        "no feasible dev table found for {:?} from seed {start_seed}",
        seat_count
    );
}

#[test]
fn exhaustive_commodity_catalog_61_entries_plus_cred_and_copy_clean() {
    let entries = CommodityCatalog::entries();
    assert_eq!(entries.len(), 61);
    assert_eq!(entries.len(), ALLOWED_COMMODITY_GLOSSARY.len());

    assert_eq!(NUMERAIRE_DISPLAY_LABEL, "Clearinghouse Marks [CRED]");
    assert_eq!(NUMERAIRE_PLAIN_LABEL, "CRED");
    assert_eq!(
        CommodityCatalog::format_numeraire(false),
        "Clearinghouse Marks [CRED]"
    );
    assert_eq!(CommodityCatalog::format_numeraire(true), "CRED");
    assert!(CommodityCatalog::lookup_str("CRED").is_none());

    let tmb = must_ok(CurrencyCode::from_bytes(*b"TMB"), "TMB code");
    assert_eq!(
        CommodityCatalog::format_raw(tmb, false),
        "Rough Timber [TMB]"
    );
    assert_eq!(
        CommodityCatalog::format_refined(tmb, false),
        "Seasoned Timber [TMB]"
    );
    assert_eq!(CommodityCatalog::format_raw(tmb, true), "TMB");
    assert_eq!(CommodityCatalog::format_refined(tmb, true), "TMB");

    let mut raw_names = BTreeSet::new();
    let mut refined_names = BTreeSet::new();
    let banned_copy_parts: [(&[u8], &[u8]); 15] = [
        (b"in", b"vest"),
        (b"pay", b"out"),
        (b"pay ", b"out"),
        (b"cash", b"out"),
        (b"cash ", b"out"),
        (b"buy-", b"in"),
        (b"buy_", b"in"),
        (b"wallet ", b"value"),
        (b"wa", b"ger"),
        (b"jack", b"pot"),
        (b"real ", b"money"),
        (b"real ", b"profit"),
        (b"$", b""),
        (b"us", b"d"),
        (b"eu", b"r"),
    ];
    let banned_copy_substrings: Vec<String> = banned_copy_parts
        .iter()
        .map(|(lhs, rhs)| {
            let mut bytes = lhs.to_vec();
            bytes.extend_from_slice(rhs);
            must_ok(String::from_utf8(bytes), "utf8 copy pattern")
        })
        .collect();

    for (entry, &(bytes, glossary_word)) in entries.iter().zip(ALLOWED_COMMODITY_GLOSSARY.iter()) {
        assert_eq!(entry.code.as_bytes(), bytes);
        assert_eq!(entry.glossary_word, glossary_word);
        assert_ne!(entry.raw_name, entry.refined_name);
        assert!(
            raw_names.insert(entry.raw_name),
            "duplicate raw_name: {}",
            entry.raw_name
        );
        assert!(
            refined_names.insert(entry.refined_name),
            "duplicate refined_name: {}",
            entry.refined_name
        );

        let looked = CommodityCatalog::lookup(entry.code);
        assert_eq!(looked, entry);
        assert_eq!(CommodityCatalog::lookup_bytes(bytes), Some(entry));
        assert_eq!(
            CommodityCatalog::lookup_str(entry.code.as_str()),
            Some(entry)
        );

        let raw_disp = CommodityCatalog::format_raw(entry.code, false);
        let ref_disp = CommodityCatalog::format_refined(entry.code, false);
        assert!(raw_disp.contains(&format!("[{}]", entry.code)));
        assert!(ref_disp.contains(&format!("[{}]", entry.code)));

        for label in [raw_disp, ref_disp, NUMERAIRE_DISPLAY_LABEL.to_owned()] {
            let lower = label.to_ascii_lowercase();
            for banned in &banned_copy_substrings {
                assert!(
                    !lower.contains(banned.as_str()),
                    "commodity label `{label}` tripped banned copy substring `{banned}`"
                );
            }
        }
    }
}

#[test]
fn league_gen_structured_errors_cover_all_variants_and_redact_sealed_seeds() {
    let sealed_seed = (1_u64 << 63) | 999_999;
    let sealed_digest = sealed_seed_sha256(sealed_seed);

    let rls_errors = [
        RecordedLayoutSeedError::SealedValueInClear {
            sealed_seed_sha256: sealed_digest.clone(),
        },
        RecordedLayoutSeedError::InvalidSealedDigest,
    ];
    for err in &rls_errors {
        let se = err.to_structured_error();
        assert_eq!(se.code, err.code());
        assert!(!se.hint.is_empty());
        assert!(!se.retryable);
        assert!(se.to_json_string().is_ok());
    }

    let feas_errors = [
        FeasibilityError::InvalidTable("bad table".to_owned()),
        FeasibilityError::PairCoversUpkeep {
            pair: (0, 1),
            coverage_ratio: 1.0,
        },
        FeasibilityError::InsufficientSurplus {
            net_surplus: -1.0,
            required_ratio: 0.15,
            actual_ratio: 0.0,
        },
        FeasibilityError::SeatEvOutOfTolerance {
            max_relative_deviation: 0.25,
            tolerance: 0.03,
            seat_evs: vec![1.0, 2.0, 1.0, 1.0],
        },
        FeasibilityError::ShapleyGuardExceeded {
            max_relative_deviation: 0.12,
            max_allowed_deviation: 0.07,
            shapley_seat_evs: vec![1.0, 1.5, 1.0, 1.0],
        },
        FeasibilityError::PairShareExceedsCap {
            pair: (0, 2),
            share: 0.60,
            cap: 0.45,
        },
        FeasibilityError::RolloutGateFailed("shortfall".to_owned()),
        FeasibilityError::SolverFailure("singular".to_owned()),
    ];
    for err in &feas_errors {
        let se = err.to_structured_error();
        assert_eq!(se.code, err.code());
        assert!(!se.hint.is_empty());
        assert!(!se.retryable);
        assert!(se.to_json_string().is_ok());
    }

    let gen_errors = [
        GenError::seed_pool_mismatch(sealed_seed, TablePurpose::Dev),
        GenError::training_logged_mismatch(sealed_seed, TablePurpose::Sealed),
        GenError::InvalidConfig("bad OPENROUTER_API_KEY=sk-or-secret999 config".to_owned()),
        GenError::NoFeasibleTableFound {
            attempts: 4,
            last_error: FeasibilityError::InsufficientSurplus {
                net_surplus: -0.5,
                required_ratio: 0.15,
                actual_ratio: 0.02,
            },
        },
    ];
    for (idx, err) in gen_errors.iter().enumerate() {
        let se = err.to_structured_error();
        assert_eq!(se.code, err.code());
        assert!(!se.hint.is_empty());
        assert!(!se.retryable);
        let text = se.format_text();
        let json = must_ok(se.to_json_string(), "StructuredError json");
        assert!(
            !text.contains(&sealed_seed.to_string()) && !json.contains(&sealed_seed.to_string()),
            "sealed seed appeared in clear in StructuredError #{idx}: {text}"
        );
        assert!(!text.contains("sk-or-secret999") && !json.contains("sk-or-secret999"));
        if idx < 2 {
            assert!(text.contains(&sealed_digest));
        }
        if idx == 3 {
            assert!(se.cause.is_some());
        }
    }

    let lp_err = LpError("dimension mismatch".to_owned());
    let lp_se = lp_err.to_structured_error();
    assert_eq!(lp_se.code, lp_err.code());
    assert_eq!(lp_se.code, "LP_ERROR");
    assert!(!lp_se.retryable);
}

#[test]
fn ring_table_to_table_spec_bridge_enforces_dev_pool_reserved_seeds_and_regent_doctrine() {
    for sc in SeatCount::ALL {
        let (seed, table) = dev_table_for_seat_count(sc, 1);
        assert_eq!(table.generator_version, GENERATOR_VERSION);
        assert_eq!(table.generator_version, "league-gen/v2.5.0");

        let tid = TableId(70_000 + u64::from(sc.as_u8()));
        let (spec, cmap, deal, eval_seed) = must_ok(
            ring_table_to_table_spec(&table, tid, &[0]),
            "ring_table_to_table_spec",
        );
        assert_eq!(spec.mode, TableMode::Club);
        assert_eq!(spec.seat_count, sc.as_u8());
        assert!(
            spec.shocks.is_empty(),
            "Club spec must preserve dynamic shocks"
        );
        assert!(spec.drand_schedule.is_none());
        let expected_pk = must_ok(eval_seed.public_key_bytes(), "eval_seed public_key_bytes");
        assert_eq!(spec.eval_vrf_pubkey, Some(expected_pk));
        assert!(spec.validate().is_ok());

        assert_eq!(spec.seats[0].identity, SeatIdentity::Human);
        assert_eq!(
            spec.seats[0].regent,
            Some(DEFAULT_CLUB_HUMAN_REGENT_DOCTRINE)
        );
        for seat in &spec.seats[1..] {
            assert_eq!(seat.identity, SeatIdentity::AiSyndicate);
            assert_eq!(seat.regent, None);
        }

        assert_eq!(cmap.seats.len(), usize::from(sc.as_u8()));
        assert_eq!(
            cmap.format_asset(AssetId::Cred, false),
            Some("Clearinghouse Marks [CRED]".to_owned())
        );
        assert_eq!(
            cmap.format_asset(AssetId::Raw(0), false),
            Some(cmap.seats[0].raw_label.clone())
        );
        assert_eq!(
            cmap.format_asset(AssetId::Refined(0), false),
            Some(cmap.seats[0].refined_label.clone())
        );

        // Verify deal & eval_seed work end-to-end with ClubHost!
        let host = must_ok(
            ClubHost::new(spec, seed, deal, eval_seed, 42),
            "ClubHost::new from bridged spec",
        );
        assert_eq!(host.table_id(), tid);
        assert_eq!(host.turn(), 1);
    }

    // Refusals: reserved test seeds, non-dev pools, version mismatch, bad human seats, coupled entropy.
    let (valid_seed, valid_table) = dev_table_for_seat_count(SeatCount::Four, 1);
    for &reserved in &RESERVED_TEST_LAYOUT_SEEDS {
        assert!(is_reserved_test_seed(reserved));
        let mut bad = valid_table.clone();
        bad.seed = reserved;
        let err = must_err(
            ring_table_to_table_spec(&bad, TableId(71_001), &[0]),
            "reserved test seed must be refused",
        );
        let se = err.to_structured_error();
        if seed_pool(reserved) == SeedPool::Sealed {
            assert!(
                !se.format_text().contains(&reserved.to_string()),
                "reserved sealed seed must stay redacted"
            );
            assert!(se.format_text().contains(&sealed_seed_sha256(reserved)));
        }
    }

    for non_dev in [
        10_005_u64,
        1_000_005,
        2_000_005,
        (1_u64 << 63) | 777,
        1_500_000,
    ] {
        let mut bad = valid_table.clone();
        bad.seed = non_dev;
        let _ = must_err(
            ring_table_to_table_spec(&bad, TableId(71_002), &[0]),
            "non-dev pool seed must be refused",
        );
    }

    let mut bad_ver = valid_table.clone();
    bad_ver.generator_version = "league-gen/v0.0.0".to_owned();
    let _ = must_err(
        ring_table_to_table_spec(&bad_ver, TableId(71_003), &[0]),
        "wrong generator version must fail",
    );

    let _ = must_err(
        ring_table_to_table_spec(&valid_table, TableId(71_004), &[0, 0]),
        "duplicate human seat must fail",
    );
    let _ = must_err(
        ring_table_to_table_spec(&valid_table, TableId(71_005), &[4]),
        "out-of-range human seat must fail",
    );

    // Explicit entropy coupled to `table.seed` must fail.
    let mut padded = [0u8; 32];
    padded[..8].copy_from_slice(&valid_seed.to_le_bytes());
    let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x21 + i; 32])).collect();
    let ev = must_ok(SealedEvalSeed::try_from_bytes([0x66; 32]), "ev");
    let _ = must_err(
        ring_table_to_table_spec_with_explicit_entropy(
            &valid_table,
            TableId(71_006),
            &[],
            padded,
            &salts,
            ev,
        ),
        "coupled deal_seed must fail",
    );
}

/// `#38`: the `RingTable -> TableSpec` bridge converts each converter's *fractional*
/// `max_runs_per_turn` binding cap into an integer `max_runs_per_turn` plus milli-unit amounts
/// **unit-preservingly**, so a binding workshop still binds at the same per-turn capacity after
/// conversion. For every converter we check that the converted capacity
/// (`max_runs_per_turn * per_run_amount`, in milli-units) reproduces the designed capacity
/// (`amount * max_runs_per_turn * 1_000`) to within integer-milli-unit rounding, and that the
/// old `ceil`-the-runs approach would have *inflated* at least one genuinely binding workshop
/// (proving the fix matters). The round trip through `spec.validate()` confirms the converted
/// recipes still satisfy every converter invariant (`max_runs_per_turn >= 1`, amounts `> 0`).
#[test]
fn ring_table_binding_converters_preserve_capacity_and_bind_cleanly_after_bridge() {
    // Absolute milli-unit slack: each converted amount is rounded to the nearest milli-unit and
    // then re-multiplied by `runs`, so the capacity can drift by at most `runs / 2` milli-units
    // per input/output. We bound `runs` and use a small multiple as the tolerance.
    let capacity_slack_milli = |runs: u32| -> i64 { i64::from(runs) / 2 + 1 };

    let mut saw_fractional_binding_cap = false;
    let mut saw_ceil_would_inflate = false;

    for sc in SeatCount::ALL {
        let (seed, table) = dev_table_for_seat_count(sc, 1);
        let tid = TableId(72_000 + u64::from(sc.as_u8()));
        let (spec, _cmap, _deal, _eval) = must_ok(
            ring_table_to_table_spec(&table, tid, &[]),
            "ring_table_to_table_spec",
        );
        // The bridged spec validates: every converted recipe keeps a binding (>= 1) run cap and
        // strictly positive amounts, so no workshop was dropped or zeroed by the conversion.
        must_ok(spec.validate(), "bridged Club spec must validate");
        assert_eq!(spec.seat_count, sc.as_u8());
        assert_eq!(spec.seats.len(), table.seats.len());

        for (seat_spec, src_seat) in spec.seats.iter().zip(&table.seats) {
            assert_eq!(
                seat_spec.converters.len(),
                src_seat.converters.len(),
                "seat {} converter count must survive the bridge",
                src_seat.seat
            );
            for (recipe, src) in seat_spec.converters.iter().zip(&src_seat.converters) {
                assert_eq!(recipe.owner, src.owner);
                assert_eq!(recipe.output_good, src.output_good);
                assert_eq!(recipe.is_secondary, src.is_secondary);
                assert!(
                    recipe.max_runs_per_turn >= 1,
                    "run cap must stay binding (>= 1)"
                );
                assert_eq!(recipe.inputs.len(), src.inputs.len());

                // Integer run cap is the nearest integer to the fractional design cap (NOT the
                // old `ceil`), so a binding cap of e.g. `2.3` converts to `2` runs, not `3`.
                let expected_runs = (src.max_runs_per_turn.round() as i64).max(1);
                assert_eq!(
                    i64::from(recipe.max_runs_per_turn),
                    expected_runs,
                    "converter run cap must round-to-nearest the fractional design cap"
                );
                let runs = recipe.max_runs_per_turn;
                let slack = capacity_slack_milli(runs);

                if src.max_runs_per_turn.fract().abs() > 1e-9 {
                    saw_fractional_binding_cap = true;
                    // The retired `ceil`-the-runs conversion would have paired `ceil(runs)` with
                    // an independently scaled per-run output, inflating capacity above design.
                    let ceil_runs = src.max_runs_per_turn.ceil() as i64;
                    let naive_out_milli = ((src.output_amount * 1_000.0).round() as i64).max(1);
                    let design_out_milli =
                        (src.output_amount * src.max_runs_per_turn * 1_000.0).round() as i64;
                    if ceil_runs * naive_out_milli > design_out_milli + slack {
                        saw_ceil_would_inflate = true;
                    }
                }

                // Output capacity preserved: runs * per_run_output ~= amount * max_runs * 1000.
                let design_out_milli =
                    (src.output_amount * src.max_runs_per_turn * 1_000.0).round() as i64;
                let got_out_milli = i64::from(runs) * recipe.output_amount;
                assert!(
                    (got_out_milli - design_out_milli).abs() <= slack,
                    "seat {} output capacity not preserved: design={design_out_milli} got={got_out_milli} (slack={slack})",
                    src.owner
                );

                // Each input's consumption capacity is preserved on the same good, in order.
                for (&(got_g, got_amt), &(src_g, src_amt)) in recipe.inputs.iter().zip(&src.inputs)
                {
                    assert_eq!(got_g, src_g, "converter input good order must be stable");
                    let design_in_milli =
                        (src_amt * src.max_runs_per_turn * 1_000.0).round() as i64;
                    let got_in_milli = i64::from(runs) * got_amt;
                    assert!(
                        (got_in_milli - design_in_milli).abs() <= slack,
                        "seat {} input[{got_g}] capacity not preserved: design={design_in_milli} got={got_in_milli} (slack={slack})",
                        src.owner
                    );
                    assert!(
                        got_amt >= 1,
                        "per-run input amount must be a positive milli-unit"
                    );
                }
                assert!(
                    recipe.output_amount >= 1,
                    "per-run output amount must be a positive milli-unit"
                );
            }
        }
        let _ = (seed, UNIT_SCALE, Units::default());
    }

    // Dev tables intentionally generate fractional binding caps (`round3(...)`), so the fixtures
    // must exercise the fractional path and demonstrate the old `ceil` approach was lossy.
    assert!(
        saw_fractional_binding_cap,
        "expected at least one fractional binding-workshop cap across dev fixtures"
    );
    assert!(
        saw_ceil_would_inflate,
        "expected the retired ceil-the-runs conversion to inflate at least one binding workshop's capacity"
    );
}

#[test]
fn headless_club_bot_seasons_24_to_32_turns_across_n4_to_6_zero_refused_zero_short_and_replay_identical()
 {
    let mut seasons_tested = 0usize;

    for sc in SeatCount::ALL {
        let mut cursor = 1_u64;
        for replica in 0..2_u64 {
            let (layout_seed, table) = dev_table_for_seat_count(sc, cursor);
            cursor = layout_seed + 1;

            let n = sc.as_u8();
            let tid = TableId(800_000 + u64::from(n) * 100 + replica);
            let bot_tie_base = 5_000 + u64::from(n) * 10 + replica;
            let deal_seed = [0x51_u8.wrapping_add(n).wrapping_add(replica as u8); 32];
            let salts: Vec<RevealSalt> = (0..n)
                .map(|s| RevealSalt([0x21_u8.wrapping_add(s).wrapping_add(replica as u8 * 7); 32]))
                .collect();
            let eval_seed = must_ok(
                SealedEvalSeed::try_from_bytes(
                    [0x71_u8.wrapping_add(n).wrapping_add(replica as u8); 32],
                ),
                "SealedEvalSeed::try_from_bytes",
            );
            let (spec, _cmap, deal, eval_seed) = must_ok(
                ring_table_to_table_spec_with_explicit_entropy(
                    &table,
                    tid,
                    &[],
                    deal_seed,
                    &salts,
                    eval_seed,
                ),
                "ring_table_to_table_spec_with_explicit_entropy",
            );

            // Drive engine STRICTLY through `ClubHost` and bot decisions STRICTLY through
            // `SeatObservation` + `PrivateMandate`.
            let mut host = must_ok(
                ClubHost::new(spec, layout_seed, deal, eval_seed, bot_tie_base),
                "ClubHost::new",
            );
            let bots: Vec<ClubBot> = (0..n)
                .map(|s| ClubBot::new(bot_tie_base + u64::from(s)))
                .collect();

            let mut live_actions_applied = 0usize;
            let mut turns_played = 0_u8;

            for t in 1..=HARD_TURN_CAP {
                if host.phase() != TurnPhase::TalkAndMarket {
                    break;
                }
                turns_played = t;

                for s_idx in 0..n {
                    let seat = Seat(s_idx);
                    let obs = must_ok(host.observe_seat(seat), "observe Pass A");
                    let mandate = obs
                        .own_mandate()
                        .copied()
                        .unwrap_or_else(|| panic!("seat {s_idx} missing own_mandate Pass A"));
                    for act in bots[usize::from(s_idx)].plan_pass_a(&obs, &mandate) {
                        must_ok(
                            host.apply_market_action(act),
                            &format!("N={n} seed={layout_seed} turn={t} seat={s_idx} Pass A"),
                        );
                        live_actions_applied += 1;
                    }
                }

                must_ok(host.begin_cancel_lock(), "begin_cancel_lock");

                let mut reveals = BTreeMap::new();
                for s_idx in 0..n {
                    let seat = Seat(s_idx);
                    let obs = must_ok(host.observe_seat(seat), "observe Pass B");
                    let mandate = obs
                        .own_mandate()
                        .copied()
                        .unwrap_or_else(|| panic!("seat {s_idx} missing own_mandate Pass B"));
                    let (pass_b_actions, bundle) =
                        bots[usize::from(s_idx)].plan_pass_b_and_bundle(&obs, &mandate);
                    for act in pass_b_actions {
                        must_ok(
                            host.apply_market_action(act),
                            &format!("N={n} seed={layout_seed} turn={t} seat={s_idx} Pass B"),
                        );
                        live_actions_applied += 1;
                    }
                    let salt =
                        RevealSalt([(s_idx.wrapping_mul(29) ^ t).wrapping_add(1).max(1); 32]);
                    reveals.insert(s_idx, OrderReveal { bundle, salt });
                }

                must_ok(
                    host.commit_and_reveal_all(&reveals),
                    "commit_and_reveal_all",
                );
                let _receipt = must_ok(host.sweep_turn(), "sweep_turn");
            }

            assert!(
                (24..=32).contains(&turns_played),
                "N={n} seed={layout_seed} closed at turn {turns_played} outside 24..=32"
            );
            assert!(
                live_actions_applied > 0,
                "bots must actually act over season"
            );
            assert_eq!(host.phase(), TurnPhase::AwaitingMandateReveal);

            let (scoreboard, log, section, metrics) =
                must_ok(host.finalize_club_season(), "finalize_club_season");
            assert_eq!(log.mode, TableMode::Club);
            assert_eq!(log.turns.len(), usize::from(turns_played));
            assert_eq!(metrics.len(), usize::from(n));

            // Verify mode-locked Club replay AND `replay_season_with_state_predicates` bit-identity
            // including JSON round-trip!
            let log_json = must_ok(serde_json::to_vec(&log), "serialize Club log");
            let decoded_log = must_ok(
                SeasonReplayLog::from_club_json_slice(&log_json),
                "SeasonReplayLog::from_club_json_slice",
            );
            let club_out = must_ok(replay_club_season(&decoded_log), "replay_club_season");
            let (pred_out, pred_section) = must_ok(
                replay_season_with_state_predicates(&decoded_log),
                "replay_season_with_state_predicates",
            );
            assert_eq!(club_out.scoreboard, scoreboard);
            assert_eq!(pred_out.scoreboard, scoreboard);
            assert_eq!(pred_out.state_digests, club_out.state_digests);
            assert_eq!(pred_out.receipts, club_out.receipts);
            assert_eq!(pred_section, section);
            assert!(
                pred_out.rejected_market_actions.is_empty(),
                "N={n} seed={layout_seed} rejected actions on replay: {:?}",
                pred_out.rejected_market_actions
            );

            let recomputed_metrics = compute_season_metrics(&pred_section);
            assert_eq!(recomputed_metrics, metrics);
            for m in &metrics {
                assert!(
                    m.held_enough_but_short_turns.is_empty(),
                    "N={n} seed={layout_seed} seat {} had held_enough_but_short_turns: {:?}",
                    m.seat,
                    m.held_enough_but_short_turns
                );
            }

            println!(
                "HEADLESS_SEASON N={n} seed={layout_seed} turns={turns_played} refused=0 held_enough_short=[] replay_bit_identical=true"
            );
            seasons_tested += 1;
        }
    }

    assert_eq!(seasons_tested, 6);
}

#[test]
fn display_text_paths_never_pass_through_secret_scrubber() {
    let over_redaction_phrases = [
        "risk-or-reward",
        "ask-or-tell",
        "desk-proj-alpha",
        "SKU SK-PROJ-1234",
        "class=\"btn-bearer active\"",
        "the standard bearer of",
    ];
    for phrase in over_redaction_phrases {
        assert_ne!(
            scrub_secret_text(phrase),
            phrase,
            "expected scrubber error-only rule to trigger on `{phrase}`"
        );
    }

    // 1. `league-gen` glossary, catalogue, numeraire labels, and default project titles.
    for entry in CommodityCatalog::entries() {
        for text in [
            entry.glossary_word.to_owned(),
            entry.raw_name.to_owned(),
            entry.refined_name.to_owned(),
            entry.raw_display(false),
            entry.raw_display(true),
            entry.refined_display(false),
            entry.refined_display(true),
        ] {
            assert!(!text.contains("[REDACTED]") && !text.contains("<REDACTED_API_KEY>"));
            assert_eq!(
                scrub_secret_text(&text),
                text,
                "glossary text tripped scrubber: {text}"
            );
        }
    }
    for numeraire in [
        NUMERAIRE_DISPLAY_LABEL,
        NUMERAIRE_PLAIN_LABEL,
        CommodityCatalog::format_numeraire(false),
        CommodityCatalog::format_numeraire(true),
    ] {
        assert!(!numeraire.contains("[REDACTED]") && !numeraire.contains("<REDACTED_API_KEY>"));
    }
    for seat_count in [SeatCount::Four, SeatCount::Five, SeatCount::Six] {
        let (_seed, t) = dev_table_for_seat_count(seat_count, 1);
        for proj in default_projects_for_seats(&t.seats) {
            assert!(!proj.name.contains("[REDACTED]"));
            assert_eq!(scrub_secret_text(&proj.name), proj.name);
        }
    }

    // 2. Player-facing `league-gen` table text + `league-core` observation, receipt, and preview
    //    summaries preserve every over-redaction phrase verbatim when placed in player-facing text.
    let (layout_seed, mut table) = dev_table_for_seat_count(SeatCount::Four, 1);
    let proj_count = table.projects.len();
    for p in &mut table.projects {
        p.name.clear();
    }
    for (idx, phrase) in over_redaction_phrases.iter().enumerate() {
        if let Some(proj) = table.projects.get_mut(idx % proj_count) {
            if !proj.name.is_empty() {
                proj.name.push_str(" / ");
            }
            proj.name.push_str(phrase);
        }
    }
    let table_json = must_ok(serde_json::to_string(&table), "serialize RingTable");
    for phrase in over_redaction_phrases {
        let escaped = must_ok(serde_json::to_string(phrase), "json string");
        let inner = &escaped[1..escaped.len() - 1];
        assert!(
            table_json.contains(inner) || table.projects.iter().any(|p| p.name == phrase),
            "RingTable lost over-redaction phrase `{phrase}`"
        );
    }
    assert!(!table_json.contains("[REDACTED]"));
    assert!(!table_json.contains("<REDACTED_API_KEY>"));

    let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x31 + i; 32])).collect();
    let eval_seed = must_ok(SealedEvalSeed::try_from_bytes([0x77; 32]), "eval_seed");
    let (_spec, cmap, _deal, _eval_seed) = must_ok(
        ring_table_to_table_spec_with_explicit_entropy(
            &table,
            TableId(810_001),
            &[0],
            [0x55; 32],
            &salts,
            eval_seed,
        ),
        "bridge",
    );
    let display_map = cmap.to_display_map();
    for asset in [
        AssetId::Cred,
        AssetId::Raw(0),
        AssetId::Refined(0),
        AssetId::Raw(3),
        AssetId::Refined(3),
    ] {
        let formatted = must_ok(
            cmap.format_asset(asset, false)
                .ok_or_else(|| format!("missing asset {asset:?}")),
            "TableCommodityMap::format_asset",
        );
        let ui_formatted = must_ok(
            display_map
                .format_asset(asset, false)
                .ok_or_else(|| format!("missing display asset {asset:?}")),
            "CommodityDisplayMap::format_asset",
        );
        assert_eq!(formatted, ui_formatted);
        assert!(!formatted.contains("[REDACTED]"));
        assert_eq!(scrub_secret_text(&formatted), formatted);
    }
    let display_json = must_ok(
        serde_json::to_string(&display_map),
        "serialize CommodityDisplayMap",
    );
    assert!(display_json.contains(&display_map.numeraire_label));
    for s in &display_map.seats {
        assert!(display_json.contains(&s.raw_label));
        assert!(display_json.contains(&s.refined_label));
    }
    assert!(!display_json.contains("[REDACTED]") && !display_json.contains("<REDACTED_API_KEY>"));

    // Note (PR #81 B2 fix): `RingTable -> TableSpec` intentionally drops free-text project names
    // (`ProjectRecipe` stores only `id`, `inputs`, and `equity_points`), and `league-core` carries
    // no free player-supplied text other than error refusal messages (`RefusedActionPreview.message`,
    // tested below as the explicit error-string exemption). End-to-end rendered UI phrase
    // preservation tests move to `league-seat-ui` in Card 5 Part B.
    println!(
        "DISPLAY_TEXT_PATH league-gen RingTable+CommodityCatalog+CommodityDisplayMap bytes={} clean=true",
        display_json.len()
    );
    let _ = layout_seed;
}

#[test]
fn refused_action_preview_message_documents_error_string_scrubber_exemption() {
    // `RefusedActionPreview.message` (`crates/league-core/src/engine.rs`) is the sole
    // player-visible `league-core` string routed through `scrub_secret_text`. Because it carries
    // an error message (never player/in-world copy), it is explicitly permitted under the
    // error-string scrubber exemption (`docs/club-mode-design.md` §2.4).
    let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x41 + i; 32])).collect();
    let eval_seed = must_ok(SealedEvalSeed::try_from_bytes([0x88; 32]), "eval_seed");
    let host = must_ok(
        ClubHost::from_explicit_setup(TableId(810_002), 4, 1, [0x66; 32], &salts, eval_seed, 42),
        "ClubHost::from_explicit_setup",
    );
    let obs = must_ok(host.observe_seat(Seat(0)), "observe Seat(0)");
    let pub_prev = obs.to_public_preview_state();

    // Case 1: Refusal due to active cancel lock (`CANCEL_LOCKED`).
    let locked_req = HumanWhatIfRequest {
        seat: 0,
        market_actions: vec![league_core::MarketAction::CancelOffer {
            seat: 0,
            offer_id: 999_999,
        }],
        cancel_lock_at: Some(0),
        bundle: SealedOrderBundle::default(),
        tie_mode: PreviewTieMode::NeutralSeed,
        assumptions: CounterpartyAssumptions::default(),
    };
    let locked_prev = must_ok(preview_what_if(&pub_prev, &locked_req), "locked preview");
    assert_eq!(locked_prev.refused_market_actions.len(), 1);
    let refused_locked = &locked_prev.refused_market_actions[0];
    assert_eq!(refused_locked.action_index, 0);
    assert_eq!(refused_locked.error_code, "CANCEL_LOCKED");
    assert!(!refused_locked.message.is_empty());
    assert_eq!(
        scrub_secret_text(&refused_locked.message),
        refused_locked.message
    );

    // Case 2: Refusal due to unknown offer via AI solo bundle preview (`UNKNOWN_OBJECT`).
    let ai_req = AiPreviewRequest {
        seat: 0,
        market_actions: vec![league_core::MarketAction::CancelOffer {
            seat: 0,
            offer_id: 999_999,
        }],
        bundle: SealedOrderBundle::default(),
    };
    let ai_prev = must_ok(
        preview_seat_bundle(&pub_prev, &ai_req),
        "ai refused preview",
    );
    assert_eq!(ai_prev.refused_market_actions.len(), 1);
    let refused_ai = &ai_prev.refused_market_actions[0];
    assert_eq!(refused_ai.error_code, "UNKNOWN_OBJECT");
    assert!(!refused_ai.message.is_empty());
    assert_eq!(scrub_secret_text(&refused_ai.message), refused_ai.message);
}

#[test]
fn club_bridge_validation_errors_and_display_map_conversions() {
    use sha2::{Digest, Sha256};

    let (_seed, valid_table) = dev_table_for_seat_count(SeatCount::Four, 1);

    let mut reserved_probe_tbl = valid_table.clone();
    reserved_probe_tbl.seed = RESERVED_TEST_LAYOUT_SEEDS[0];
    let err_reserved_probe = must_err(
        ring_table_to_table_spec(&reserved_probe_tbl, TableId(81_700), &[0]),
        "non-dev reserved seed must be rejected",
    );
    assert!(
        err_reserved_probe
            .to_string()
            .contains("SEED_POOL_MISMATCH"),
        "unexpected non-dev reserved err: {err_reserved_probe}"
    );

    if let Some(dev_reserved) = RESERVED_TEST_LAYOUT_SEEDS
        .iter()
        .copied()
        .find(|&s| seed_pool(s) == SeedPool::Dev)
    {
        let mut reserved_tbl = valid_table.clone();
        reserved_tbl.seed = dev_reserved;
        let err_reserved = must_err(
            ring_table_to_table_spec(&reserved_tbl, TableId(81_701), &[0]),
            "dev reserved seed must be rejected",
        );
        assert!(
            err_reserved.to_string().contains("RESERVED_SEED_FORBIDDEN"),
            "unexpected reserved err: {err_reserved}"
        );
    }

    let mut sealed_tbl = valid_table.clone();
    sealed_tbl.seed = 1_u64 << 63;
    let _ = must_err(
        ring_table_to_table_spec(&sealed_tbl, TableId(81_702), &[0]),
        "sealed seed must be rejected",
    );

    let mut ver_tbl = valid_table.clone();
    ver_tbl.generator_version = "wrong-gen-v0".to_owned();
    let err_ver = must_err(
        ring_table_to_table_spec(&ver_tbl, TableId(81_703), &[0]),
        "wrong generator_version must be rejected",
    );
    assert!(err_ver.to_string().contains("generator_version"));

    let mut num_tbl = valid_table.clone();
    num_tbl.numeraire_code = "USD".to_owned();
    let err_num = must_err(
        ring_table_to_table_spec(&num_tbl, TableId(81_704), &[0]),
        "wrong numeraire_code must be rejected",
    );
    assert!(err_num.to_string().contains("numeraire_code"));

    let err_oob_seat = must_err(
        ring_table_to_table_spec(&valid_table, TableId(81_705), &[99]),
        "out-of-range human seat must be rejected",
    );
    assert!(err_oob_seat.to_string().contains("out of range"));

    let err_dup_seat = must_err(
        ring_table_to_table_spec(&valid_table, TableId(81_706), &[0, 0]),
        "duplicate human seat must be rejected",
    );
    assert!(err_dup_seat.to_string().contains("duplicate"));

    // Explicit entropy bridge rejects padded and hashed deal_seed/eval_seed couplings.
    let mut padded = [0u8; 32];
    padded[..8].copy_from_slice(&valid_table.seed.to_le_bytes());
    let hashed: [u8; 32] = Sha256::digest(valid_table.seed.to_le_bytes()).into();
    let salts: Vec<RevealSalt> = (0..4).map(|i| RevealSalt([0x21 + i; 32])).collect();
    let eval_good = must_ok(SealedEvalSeed::try_from_bytes([0x7A; 32]), "eval_good");
    let err_deal = must_err(
        ring_table_to_table_spec_with_explicit_entropy(
            &valid_table,
            TableId(81_707),
            &[0],
            padded,
            &salts,
            eval_good,
        ),
        "coupled deal_seed must fail",
    );
    assert!(err_deal.to_string().contains("deal_seed"));

    let eval_coupled = must_ok(SealedEvalSeed::try_from_bytes(hashed), "eval_coupled");
    let err_eval = must_err(
        ring_table_to_table_spec_with_explicit_entropy(
            &valid_table,
            TableId(81_708),
            &[0],
            [0x3B; 32],
            &salts,
            eval_coupled,
        ),
        "coupled eval_seed must fail",
    );
    assert!(err_eval.to_string().contains("eval_seed"));

    // Exercise TableCommodityMap::format_asset and CommodityDisplayMap::from conversion.
    let cmap = league_gen::TableCommodityMap::from_ring_table(&valid_table);
    assert_eq!(
        cmap.format_asset(AssetId::Cred, false).as_deref(),
        Some(NUMERAIRE_DISPLAY_LABEL)
    );
    assert_eq!(
        cmap.format_asset(AssetId::Cred, true).as_deref(),
        Some(NUMERAIRE_PLAIN_LABEL)
    );
    let raw0 = cmap.format_asset(AssetId::Raw(0), false);
    let raw0_plain = cmap.format_asset(AssetId::Raw(0), true);
    let ref0 = cmap.format_asset(AssetId::Refined(0), false);
    let ref0_plain = cmap.format_asset(AssetId::Refined(0), true);
    assert!(raw0.is_some() && raw0_plain.is_some());
    assert!(ref0.is_some() && ref0_plain.is_some());
    assert_eq!(cmap.format_asset(AssetId::Raw(99), false), None);
    assert_eq!(cmap.format_asset(AssetId::Refined(99), true), None);

    let dmap_from = league_seat_types::CommodityDisplayMap::from(&cmap);
    assert_eq!(dmap_from, cmap.to_display_map());
}
