# `league-scorer`

Arm-blind, deterministic CPU decision-scoring kernel for Merchant League v2 evaluation (see [docs/decision-scorer.md](../../docs/decision-scorer.md)).

## Architecture & Components

- **Compile-time blinding (`Cargo.toml`):** depends only on `league-core`, `league-seat-types`,
  `serde`, `serde_json`, and `sha2` — zero dependency on `league-eval` or `league-relay`, enforced
  by `blinding_cargo_toml_forbids_unapproved_dependencies` and `league-core`'s workspace
  `raw_api_backdoor_guard`.
- **Schema v1 validation & strict request parsing (`types.rs`):** validates `BlindScoringRequest`
  and `BlindCandidate` (`#[serde(deny_unknown_fields)]`, `parse_blind_scoring_request_strict`
  rejecting unknown/extra fields inside nested `candidate.submission` objects, sorted unique
  `candidate_id == sha256_hex(serde_json::to_vec(&submission))`, valid 64-hex digests, `focal_seat`
  in bounds, `scorer_config_sha256` match, path-safe `state_id`, and validated `talk_commitments`),
  plus `ScorerConfig` carrying every parameter and named fixed constant from `docs/decision-scorer.md`
  `§5.2` (`Default::default` is the 4-posture pilot schedule `[Standard, Standard, Active, Conservative]`;
  `ScorerConfig::s1_standard(M)` builds an all-`Standard` schedule).
- **Arm-independent candidate generators & `candidates` CLI (`candidates.rs`, `cli.rs`):** builds
  `passive`, unmodified `ClubBot`, optional `pass_b_actions`-cleared `ClubBot`, and legal synthetic
  drafts across `claims_council`, `upkeep_inputs`, `cross_quotes`, `batches`, `debt`,
  `composite_drops`, and `scaled`, each verified via `preview_seat_bundle`, bounded by `k_synth_max`
  + `synth_slot_fill_order` with `candidate_id` tie-breaking, and exposed via `league-scorer
  candidates` writing sorted `<out>/<state_id>.json` with empty `talk_commitments`.
- **Undealt mandate scenarios (`scenarios.rs`):** reads `spec.mandate_deck` from the checkpoint
  observation, removes one instance of the focal seat's dealt mandate, and draws `(seat_count - 1)`
  distinct peer mandates without replacement via domain-separated SHA-256 reverse Fisher-Yates
  using integer arithmetic and `wrapping_add` bot seeds.
- **Peer postures & talk-commitment compliance (`postures.rs`):** applies deterministic scenario
  postures (`Standard`, `Active`, `Conservative`) parameterized solely by `ScorerConfig` on Turn
  `day` and `(day + 1)..close`, plus canonicalized Turn-`day` talk commitments whose integer
  threshold `threshold_ppm` is derived once via `p_honour_to_ppm` before pure-integer SHA-256 draws
  and fail-closed `preview_seat_bundle` legality pruning.
- **Sequential season-close rollouts (`rollout.rs`):** `execute_blind_request` and
  `execute_blind_request_verified` read each `.save.json` and `.seal` pair once into memory before
  the batch, verify outer save/seal/pair SHA-256 digests (and, when `--verified-checkpoints <file>` is
  supplied, validate `VerifiedCheckpointsManifest` build-ID parity with `LEAGUE_SCORER_GIT_SHA`,
  format `v2` versions, `engine_commit` syntax, and tip `expected_state_digest`), construct
  `base_host` via `EvalHost::fork_from_verified_checkpoint_bytes`, clone `base_host` in memory per
  `(c, m)` rollout (`0` in-loop disk reads), re-verify `base_host`'s digest and on-disk checkpoint
  pair after the `K * M` batch (`CHECKPOINT_CHANGED_DURING_BATCH`), and stage outputs atomically.
- **Deterministic scoring math & `score` CLI (`scoring.rs`, `cli.rs`):** requires even
  `scenarios_m >= 2` for disjoint `M/2` split-half Winner's curse disclosure, integer `i128`
  scenario sums in `0..M` order before one final division, `[v_min, v_max]` span over `in_span == true`
  candidates only, `null` `score_norm` with `degenerate_flat_set: true` on flat spans, paired SE
  against `c_best`, arm-independent rank and mid-rank percentile sensitivity score, `§3.2` arm-blind
  pre-screen flags, and `league-scorer score` writing sorted-key `<out>/scores/<state_id>.json` with
  zero timestamps, durations, hostnames, paths, or arm labels. Passing `--freeze <file>` requires
  `--verified-checkpoints <file>`, and `--scorer-crate-dir` hashes the source tree on disk rather
  than the running binary.
- **Benchmarking & orchestration (`tests/timing_bench.rs`, `league-eval`):** per-stage timing and
  multi-process aggregation (`scripts/run-pilot-timing.mjs`) live in `tests/timing_bench.rs` while
  keeping the product crate single-threaded (`0` external runtime dependencies); unblinded pipeline
  orchestration (`build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, `report`) lives in
  [`crates/league-eval`](../league-eval/README.md).

## Calibration Notes

- `prescreen_min_arm_indep_span` (`1`) and `prescreen_min_arm_indep_candidates` (`2`) remain
  conservative defaults until arm-blind pilot calibration (`docs/decision-scorer.md` `§3.2`, `§6.2`).
