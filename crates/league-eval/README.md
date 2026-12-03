# `league-eval`

Merchant League Evaluation Mode harness, frozen-state branch runner, deterministic state selector, and unblinded S3a/S3b decision-scorer pipeline (see [docs/eval-harness.md](../../docs/eval-harness.md) and [docs/decision-scorer.md](../../docs/decision-scorer.md)).

## End-to-End Pipeline

```text
play  ──►  select  ──►  branch  ──►  build-blind-inputs  ──►  verify-checkpoints
                                                                      │
report  ◄──  join  ◄──  league-scorer score  ◄──  freeze  ◄───────────┘
```

Run `league-eval <COMMAND> --help` for full per-command flags, defaults, and multi-value syntax.

## Subcommands

### 1. Simulation & Checkpoint Selection

- **`play`** — Play up to `--turns` full turns under `--arm <off|control|on>` and
  `--communication <talk|silent>`, saving pre-act checkpoints and recorded act submissions. Supports
  `"ClubBot"`, `"random-legal"`, `"always-defect"`, and `"tit-for-tat"` (`talk`-only; refused under
  `silent` with `BASELINE_REQUIRES_TALK`) file-backed policies alongside `"local"` OpenAI-compatible
  model seats.
  ```bash
  league-eval play --game-dir runs/g01 --seats seats.json --wrapper wrapper.md --arm off --communication talk --seed 1
  ```
- **`select`** — Deterministically sample stratified early/mid/late pre-act checkpoints across games
  (`selection_list.json`).
  ```bash
  league-eval select --games runs/g01,runs/g02 --per-game 6 --strata 2,2,2 --selection-seed 42 --out selected/selection_list.json
  ```
- **`branch`** — Replay frozen pre-act checkpoints across `--arms <off,control,on>` and
  `--communication <talk|silent>` while holding peer actions fixed (`COMMUNICATION_CONDITION_MISMATCH`
  if the source checkpoint disagrees).
  ```bash
  league-eval branch --list selected/selection_list.json --seats seats.json --wrapper wrapper.md --arms off,control,on --out branches/
  ```
- **`seed-block`** — Generate a deterministic 4-seat Latin-square rotational seed-block manifest and
  rotated `*.seats.json` files (`4` seat rotations per seed) for full-season cross-play blocks,
  optionally initializing master Turn-0 checkpoints and duplicate `rot-0..rot-3` forks via
  `--init-turn0` (and optional `--bot-tie-seed <u64>`).

### 2. Arm-Blind Preparation, Trust & Freeze

- **`build-blind-inputs`** — Scan homogeneous `--run <dir>...` directories (`MIXED_COMMUNICATION_CONDITIONS`
  if `talk` and `silent` mix), extract committed decisions, first valid tool drafts, and closed-grammar
  `talk_rules_v2` peer trade commitments (skipped cleanly with zero counts under `silent`), merge
  with `league-scorer` arm-independent candidates by `candidate_id`, and write disjoint `--out-blind`
  (`BlindScoringRequest` v1 with zero arm/path/timestamp metadata) and `--out-arm-map` (`ArmMapStateFile`).
  ```bash
  league-eval build-blind-inputs --run branches/ --config scorer_config.json --scorer-seed 7 \
    --out-blind blind/ --out-arm-map arm_map/ --out-checkpoints checkpoints/
  ```
- **`verify-checkpoints`** — Causally replay every format-`v2` pre-act checkpoint inside
  `--checkpoints <dir>` from Turn 0 (`v1` refused with `INCOMPATIBLE_ENGINE_OR_SCHEMA_VERSION`),
  verify VRF proofs/digests, `seat_count == 4`, and a 1-turn `ClubBot` probe, mark verified files
  read-only, and write write-once `verified_checkpoints.json` (see [`docs/checkpoint-trust.md`](../../docs/checkpoint-trust.md)).
- **`freeze`** — Enforce clean git worktree (`DIRTY_GIT_WORKTREE`), homogeneous communication
  provenance, and verified checkpoint parity (`--verified-checkpoints <file>`), hash
  `crates/league-scorer/**`, and write write-once `scorer_freeze.json` before invoking
  `league-scorer score --freeze scorer_freeze.json --verified-checkpoints verified_checkpoints.json`.

### 3. Unblinding & Statistical Reporting

- **`join`** — Verify `scorer_freeze.json`, `verified_checkpoints.json`, blind-input manifest digests,
  and `control` wording-arm locks, then join `<scores>/*.json` with `arm_map/` by
  `(state_id, candidate_id)` into `joined_decisions.json` and `per_arm_summary.json` (including
  mechanism diagnostics and optional `--source-game <dir>` deal-keeping rates without exporting prose).
- **`report`** — Aggregate homogeneous `branch` directories (optionally joined with
  `joined_decisions.json` for regret, sensitivity, revision-gain, reasoning-length, and honour-rate
  summaries, plus optional `--seed-block <file>` `(seed, rotation)` coverage checks), exclude voided
  games (`MODEL_SEAT_REGENT_INTERVENTION`) from valid metrics, and emit JSON or plain-text summary
  tables with paired sign-flip p-values and studentized seed-cluster bootstrap confidence intervals.
  ```bash
  league-eval report --branches branches/ --joined joined/joined_decisions.json --seed-block sb/seed_block_manifest.json --format text
  ```

## Boundary With `league-scorer`

`league-eval` depends on [`league-scorer`](../league-scorer/README.md) to generate arm-independent
candidates and compute canonical digests, while `league-scorer` has zero compile-time or runtime
dependency on `league-eval` or `league-relay`. Only `league-eval` handles arm labels, `arm_map/`,
wording labels, tool sidecars, and whisper prose.
