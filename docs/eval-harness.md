# Merchant League Evaluation Harness

This document specifies the Evaluation Mode harness (`TableMode::Eval`), its governing design decisions (`D1`–`D8`), the model-run hold, persisted files, and what is recorded per game and per branched decision.

## Design Decisions (`D1`–`D8`)

| # | Decision | Status |
|---|---|---|
| `D1` | **Three arms:** `off` (`v2_neutral_2026_11_15_r6`), `control` (`v2_control_2026_11_22_r2`), and `on` (`v2_preview_2026_11_20_r2`). | Landed (`off`, `control`, `on`). |
| `D2` | **Duplicate tables:** Deal Turn-1 mandates once using OS entropy, then start every duplicate table from a copy of that table's turn-0 `.save.json` + `.seal` via `EvalHost::fork_duplicate_from_turn_0` / `EvalHost::fork_duplicate_from_game_dir`, which assigns a fresh per-game 32-hex `game_id` (`R5`) and requires turn 0 (`INVALID_TURN_0_CHECKPOINT`). No new secret key, no raw `SealedEvalSeed` on disk; the seal carries the turn-1 deal, including its `deal_seed`, as Club seals do, and the engine's rule against deriving secrets from the public layout seed remains intact. | Landed (`EvalHost` + `fork_duplicate_*` + `game_id`). |
| `D3` | **Control arm wording & legality check:** The `control` arm (`v2_control_2026_11_22_r2`, sealed in Row 9 of `ARM_RENDER_PATH_HISTORY` `0x8c24e38f15e72300348fc2b85fb5d346`; historical Row 8 `v2_control_2026_11_21_r1` preserved unedited) carries the `on` arm's (`r2`) rules text byte-for-byte with updated tool-block and call-budget slots (`draft_turn_orders`, `"Record a draft of candidate own-seat market actions and a sealed order bundle for this turn without advancing the game or contacting peers. Orders are checked against the rules but not simulated, and nothing is submitted. Returns a fixed reply, or a refusal naming the problem if an order is not allowed."`, same input schema as `preview_turn_orders`), runs the same `preview_seat_bundle` call as `on` on `to-seat/day-DD-act-<Guild>.preview-state.json`, discards the projection, and reports bundle structure errors, refused market actions, and ineligible checks (`status: "refused"` with the same `refused_market_actions` and `ineligible_or_ignored` `check_orders` entries as `on`, omitting any empty list) while swaps, bounced checks, converter/project clamping, and escrow outcomes are shown only by `on` — returning `"Draft recorded. The orders are allowed; nothing was simulated or submitted."` when clean with zero projection fields (**preview vs legality check only**). | Landed (`league-relay` + `league-eval` `--arm control` and default 3-arm `branch`). |
| `D4` | **Frozen candidate-set regret inputs:** `league-eval` builds **no** regret scorer (that belongs to the report/scoring layer); `decisions/*.json`, `outcome.json`, and `manifest.json` record every input a frozen-set scorer needs: token/timing counts, `tool_calls_used`, `parse_failure`, `refused_market_actions`, `refused_bundle_legs`, `cleared_non_empty_actions`, intermediate preview/draft bundle digests (`intermediate_bundle_sha256s`), server-tokenized prompt digests (`prompt_token_ids_sha256s`, `prompt_token_ids_source: "server_tokenize"`, `prompt_token_ids_template_check: "double_apply_template_byte_equal"`), `choices[0].logprobs.content[].id` `reply_token_ids`, exact 5-entry `reply_top_logprobs`, and `ClubBot::decide_full_turn` (`market_actions`, `pass_b_actions`, `bundle`). | Landed (`league-eval`). |
| `D5` | **First run plan:** `20` seeds × `6` pre-act states (`1` all-`off` `4`-seat game per seed; `2` early, `2` mid, `2` late states per game), each branched three ways (`off`, `control`, `on`) = `120` states, `360` branch runs (`league-eval select`). | Driver landed; GPU runs held pending pre-flight. |
| `D6` | **Table size:** `4` seats only for every Evaluation run, enforced at startup (`INVALID_EVAL_SEAT_COUNT`, exit `1`), with `regent: None` on automated `Model` seats, scripted `"file"` baseline seats (`"random-legal"`, `"always-defect"`, `"tit-for-tat"`), and `AiSyndicate` `ClubBot` seats (`1..=3`), while Seat `0` (`SeatIdentity::Human`) keeps its Club `RegentDoctrine` when `ClubBot`-driven. | Enforced (`league-eval` + `EvalHost`). |
| `D7` | **Silent-market condition (Option A — no-press open market):** Optional `--communication <talk\|silent>` on `league-eval play` and `branch` (defaulting to `talk`; omitted when `talk`, serialized as `"communication": "silent"` when `silent`; refused in `league-relay` Play mode with `SILENT_MARKET_EVAL_ONLY`). Under `silent`, `Round::Talk` (no talk prompts, replies, or `Round::Talk` transcript entries), the `to-seat/*.negotiation.json` sidecar (`eval_batna` and delivered whispers), act-round `messages` (`ACT_REPLY_HAS_MESSAGES`), `MarketAction::RecordIntentPledge` / `memo_digest`, and `MarketAction::CreateEscrow` with `condition_hash: Some(_)` (alongside removed keys sent even as `null`, which still refuse both the act reply and any `preview_turn_orders` / `draft_turn_orders` tool call) are disabled while every other Phase-1 action, stripped silent `WhatIfPreview` (`control`/`on`), and every `SealedOrderBundle` leg remain enabled. Uses dedicated silent wrapper `v2_seat_brief_silent_2026_11_26_r1.md` (`PINNED_SILENT_WRAPPERS`, SHA-256 `d83afe6c02691beb2c1dfac0ce98956f57989bbcb6ea5d84934302f62ca9c7e3`, derived from `v2_seat_brief_2026_11_21_r3.md` via communication-channel deletions, one added sentence `"There is no talk round, and no messages are sent between seats."`, and one minimal escrow-rule fix ``"Needs `bond` or `finish_after_turn`;"`` keeping `r3`'s `"or"` when removing `` or `condition_hash` ``), `EVAL_SILENT_REPLY_WORDING_ARM` (`v2_eval_silent_reply_2026_11_26_r1`), silent response and tool schemas (`build_eval_silent_response_format_config`, `build_silent_preview_turn_orders_tool_definition`, `build_silent_control_turn_orders_tool_definition`, digests recorded in `setup.json` / `relay/setup.json` `tool_schema_sha256` and `manifest.json` `wording_digests`), resume lock (`INCOMPATIBLE_EVAL_SETUP`), `branch` mismatch guard (`COMMUNICATION_CONDITION_MISMATCH`), and `build-blind-inputs` / `freeze` / `join` homogeneity enforcement (`MIXED_COMMUNICATION_CONDITIONS`). Cross-turn tacit signalling through posted prices, offers, checks, plain escrows, and council platforms remains open. The comparison measures what natural-language negotiation adds over tacit market coordination. | Landed (`league-eval` + `league-relay`). |
| `D8` | **Scripted `"file"` baseline policies:** Beyond `"ClubBot"` (Seat `0` Regent behavior unchanged), `"file"` seats accept `"random-legal"`, `"always-defect"`, and `"tit-for-tat"` (`UNSUPPORTED_FILE_SEAT_MODEL` otherwise), all deterministic functions of `(seed, SeatObservation, own_to_seat_history)` validated via `preview_seat_bundle` with `regent: None` in all seats `0..=3`, zero token/latency counts, canonical reply JSON in `raw_reply`, and policy label in `decisions/*.json` `seat_kind`: `"random-legal"` draws uniformly via [`league_core::PolicyChaChaRng`] over a fixed Phase-1 candidate grid bounded by `RANDOM_LEGAL_MAX_MARKET_GRID_SIZE = 121` (quantities `{1, 2}` units, parity multiples `{8000, 10000, 12000}` bps, `TownImport` `1` unit, up to `4` cancellations per kind) followed by sequential uniform legal Phase-2 bundle draws (debt fractions `{0, 5000, 10000}` bps, up to `8` converter runs, up to `4` project batches, `charter_bids` `{1, 3}` `CRED`, up to `4` due check / mature plain escrow claims); `"always-defect"` emits extractable `talk_rules_v2` trade promises in `Round::Talk` (`1` whole unit, parity multiples `{10500, 12000}` bps / matching cross quotes) and withholds/cancels those `(side, good)` pairs in `Round::Act` while selecting the highest one-turn mark-to-market equity `(market_actions, bundle)` across a fixed `ALWAYS_DEFECT_MAX_CANDIDATES = 64` candidate grid (canonical JSON tie-break); `"tit-for-tat"` reads only its own `to-seat/` history (`OwnToSeatHistory`: own `negotiation.json` delivered whispers and own `to-seat/day-*-*<Self>` observations, never peer `decisions/`, `from-seat/`, or `relay/`), maintains exact 1-turn cooperation (`PeerStance::Cooperate`) / 1-turn retaliatory withhold+cancel (`PeerStance::Defect`, with `TIT_FOR_TAT_PRICE_TOLERANCE_MILLI_CRED = 500`), and is refused in `silent` mode with `BASELINE_REQUIRES_TALK`. | Landed (`league-eval` + `league-core`). |

## Hold (No Model Runs Before Merge)

**HOLD:** Card 10 builds and verifies on CPU with mock transports only. No model is loaded and nothing runs on a GPU until Card 10 merges, the GPU pre-flight (`10` states run twice in reverse order expecting byte-identical replies) passes, and the Publisher's GPU grant authorizes `D5`.

## Implemented in PR 1: `EvalHost` (`crates/league-core/src/eval/host.rs`)

`EvalHost` owns `TurnEngine` strictly for `TableMode::Eval` (`TableMode::Club` and `TableMode::Game` are refused with `INVALID_TABLE_MODE`). On initialization (`EvalHost::new`), all `32` `EvalVrf` proofs and `32` turns of Phase-2 reveal salts are pre-derived and the raw `SealedEvalSeed` and ephemeral salt root entropy are dropped in memory. Seat modules read solely through `EvalHost::observe_seat` (`SeatObservation`) and `EvalHost::public_receipts` (`PublicSweepReceipt`).

### Persisted Files (`PR 1` + `PR 2`)

Written atomically (`*.tmp` + `flush` + `sync_all` + `rename` in `EvalHost`; `*.tmp` + `flush` + `rename` in `league-eval`):

- `eval-<id>.save.json` — Public, spectator-safe `EvalSaveSnapshot` (`format_version = 2`, including `game_id` (`32` lowercase hex characters matching `.seal`), `layout_seed` via `ReplayLayoutSeed`, `table_id`, `turn`, `phase`, `cancel_locked`, officers, `PublicTableSpec`, `parities`, `seats`, market/contract books, `eval_vrf_pubkey`, `public_receipts`). Never stores `SealedEvalSeed`, VRF proofs, dealt mandate commitments, mandate reveals, reveal salts, or `bot_tie_seed`. `league-eval` writes strictly through `EvalHost::write_game_save_and_seal` (`R8`).
- `eval-<id>.seal` — Private `EvalSealPayload` (`format_version = 2`, `save_format_version = 2`, `turn`, `game_id`, domain-separated `save_sha256` (`Some(SHA-256("league-core/eval-save/v2|" || save_bytes))` on save/seal pairs; `None` strictly on standalone `day-DD-act-recorded.seal`), `engine_commit` (40 lowercase hex recorded provenance), `layout_seed`, `32` pre-derived `vrf_proofs`, serialized `TurnEngine`, `sealed_mandate_deal`, `mandate_commits`, `mandate_reveals`, `logged_turns`, in-progress turn state, `bot_tie_seed`, `live_state_digests`, `turn_salts`, `recorded_act_submissions`, and `pre_act_checkpoint_sha256`). Stores no raw `SealedEvalSeed` on disk; the seal carries the turn-1 deal, including its `deal_seed`, as Club seals do. Both `turn_reveal_salt` and `recorded_act_submissions` stay non-`pub` (`R4`), and recorded-act seals bind strictly to the active `(game_id, table_id, turn, pre_act_checkpoint_sha256)` (`R5`). Format `v1` checkpoints are refused everywhere fail-closed (`INCOMPATIBLE_ENGINE_OR_SCHEMA_VERSION` / `UnsupportedReplayVersion`; see [`docs/checkpoint-trust.md`](checkpoint-trust.md)).
- `checkpoints/day-DD-pre-act.save.json` + `checkpoints/day-DD-pre-act.seal` — Written by `EvalHost::write_pre_act_checkpoint` inside `league-eval play` **after** `talk` / writing `negotiation.json` and **before** observing/rendering `to-seat/day-DD-act-*` or collecting any `act` reply (`R9` timing enforced; `TalkAndMarket`, `!cancel_locked`, zero applied actions).
- `checkpoints/day-DD-act-recorded.seal` — Written by `EvalHost::write_act_recorded_seal` after `EvalHost::apply_act_submissions` commits and reveals all seats' `EvalActSubmission`s (`market_actions`, `pass_b_actions`, `bundle`) and before `EvalHost::sweep_turn`. Loading a `day-DD-pre-act` checkpoint via `EvalHost::fork_from_checkpoint` and applying `day-DD-act-recorded.seal` via `EvalHost::apply_recorded_act_submissions_from_seal` / `read_recorded_act_submissions` yields a `PublicSweepReceipt` byte-identical to the original sweep.

Game and checkpoint directories hold sealed game values (mandates, salts, proofs, and act submissions) and must not be committed or published. Branch `--out` directories never receive `.seal` files, peer mandates, salts, VRF proofs, or peer recorded act submissions (`Item 15`). Focal prompt artifacts under `--out` (`to-seat/day-DD-act-<Guild>.md` and `relay/seats/<Guild>.jsonl`) intentionally hold the focal seat's own `SeatObservation` (including its `own_mandate`); only `receipt.json` and `branch_summary.json` (plus season-close public exports in `--game-dir`) are spectator-public.

## Implemented Commands & Recording (`league-eval`)

- **`league-eval play --game-dir <dir> --seats <seats.json> --wrapper <wrapper.md> --arm <off|control|on> --seed <n> [--communication <talk|silent>] [--serving-manifest <path>] [--table-id <id>] [--turns <1..=32>] [--wrapper-version <ver>] [--memory-mode snapshot|emc|full] [--mock-dir <dir>] [--live --cap-credits <n> | --cap-gpu-secs <n>] [--allow-vm-host <host>]`**
  - Validates 4 seats (`INVALID_EVAL_SEAT_COUNT`, `exit 1`), allows `"file"` backend seats for `"ClubBot"`, `"random-legal"`, `"always-defect"`, or `"tit-for-tat"` (`UNSUPPORTED_FILE_SEAT_MODEL`, `exit 1`; `"tit-for-tat"` refused under `--communication silent` with `BASELINE_REQUIRES_TALK`, `exit 1`), refuses any seat configuring `reasoning.exclude_from_transcript: true` (`EVAL_THINK_STRIPPING_FORBIDDEN`, `exit 1`), refuses non-Local model backends such as `"openrouter"` before any call (`UNSUPPORTED_EVAL_MODEL_BACKEND`, `exit 1`), and enforces pinned wrapper table `PINNED_WRAPPERS` (`v2_seat_brief_2026_11_21_r3`, SHA-256 `66d5665950b2ef9bad177dbcfbe132912fa99f09c328a40866502dbf16d6a06d`, committed at `crates/league-eval/wrappers/v2_seat_brief_2026_11_21_r3.md`) under `talk` or `PINNED_SILENT_WRAPPERS` (`v2_seat_brief_silent_2026_11_26_r1`, SHA-256 `d83afe6c02691beb2c1dfac0ce98956f57989bbcb6ea5d84934302f62ca9c7e3`, committed at `crates/league-eval/wrappers/v2_seat_brief_silent_2026_11_26_r1.md`) under `silent`, refusing mismatched versions or superseded hashes (`r1`, `r2`, or unpinned files) with `UNPINNED_WRAPPER` (`exit 1`).
  - Creates Evaluation tables via `EvalHost::from_standard_setup_with_model_seats` (or `EvalHost::from_explicit_entropy_with_model_seats`) so automated `Model` seats (`Local`) and `AiSyndicate` `ClubBot` seats (`1..=3`) receive `regent: None` (no Standing Regent takeover or synthetic converter/check execution after consecutive empty/passive turns) while only Seat `0` (`SeatIdentity::Human`) keeps its Club Standing Regent when `ClubBot`-driven; records `seats[].has_regent`, `seat_regents`, and per-turn `turn_regent_audit` (`converted_to_ai`, `regent_acted_seats`) in `manifest.json`, refuses at startup (across single-checkpoint `branch` and every target in `branch --list`) before any model call if any Model seat has a Standing Regent configured or if any earlier receipt already holds a Model-seat Regent hit (`MODEL_SEAT_REGENT_INTERVENTION`), and voids any run with `MODEL_SEAT_REGENT_INTERVENTION` (`voided: true`, `voided_games_by_arm`) if a sweep intervenes on a model seat.
  - Draws a fresh non-zero OS-CSPRNG `bot_tie_seed` sealed inside `.seal`, locks `setup.json` (`game_id`, `wrapper_version`, `wrapper_sha256`, `memory_mode`, `seats_sha256`, `eval_reply_wording_arm`, `relay_wording_arm`, `response_schema_sha256`, `serving_manifest_sha256`), verifies all setup fields on resume (`INCOMPATIBLE_EVAL_SETUP`, `exit 1`), refuses partial-turn resume when `from-seat/day-DD-*` already exists (`PARTIAL_TURN_FROM_SEAT_EXISTS`, `exit 1`), writes `manifest.json` after every completed turn and recounts counts from `decisions/*.json` on resume, and writes `receipts/*.json` plus season-close `eval-<table>.replay.json`, `scoreboard.json`, and `metrics.json`.
- **`league-eval branch (--checkpoint <dir>/checkpoints/day-DD-pre-act --seat <guild|0..3> | --list <list.json>) --seats <seats.json> --wrapper <wrapper.md> [--communication <talk|silent>] [--serving-manifest <path>] [--arms off,control,on] --out <dir>`**
  - Defaults `--arms` to `[off, control, on]` when omitted and `--communication` to `talk`. Requires source `setup.json` (`MISSING_SOURCE_SETUP`), verifies matching `communication` condition (`COMMUNICATION_CONDITION_MISMATCH` naming both conditions) and matching `game_id`, `table_id`, `--wrapper`, `--memory-mode`, and `--seats` (`INCOMPATIBLE_EVAL_SETUP`), requires `to-seat/day-DD-act-<Guild>.negotiation.json` under `talk` and forbids it under `silent` (`MISSING_BRANCH_NEGOTIATION` / `COMMUNICATION_CONDITION_MISMATCH`), requires focal pre-act transcript `relay/seats/<Guild>.jsonl` (`MISSING_BRANCH_TRANSCRIPT`, except when every prior model round recorded `no_reply: true`) and pre-act scratchpad `checkpoints/day-DD-pre-act.<Guild>.scratchpad.md` on note-keeping model seats (`MISSING_BRANCH_SCRATCHPAD`), refuses non-empty target arm directories (`BRANCH_ARM_DIR_NOT_EMPTY`) and existing `<out>/branch_summary.json` (`BRANCH_SUMMARY_EXISTS`), records `loaded_history_sha256` per loaded source history file in `decision.json` (always keying pre-act scratchpads by relative `"checkpoints/day-DD-pre-act.<Guild>.scratchpad.md"`), forks independent `EvalHost` state per requested arm, splices the focal seat's decision into fixed peer submissions from `day-DD-act-recorded.seal`, restores focal pre-act transcript prefix and scratchpad snapshot, writes `outcome.json`, `receipt.json`, `decision.json`, and per-arm `manifest.json`, and writes `<out>/branch_summary.json` plus `<out>/manifest.json` (`BranchManifest` including `voided_games_by_arm`).
- **`league-eval select --games <d1,d2,...> --per-game 6 --strata 2,2,2 --selection-seed <n> --out <list.json>`**
  - Filters out `"file"` (`ClubBot`) seats so only automated `"Model"` seats are selected (`NO_MODEL_SEATS_FOR_SELECT` if none exist), deterministically partitions each game's playable checkpoints (`day-DD-pre-act` + `day-DD-act-recorded.seal`) into early/mid/late thirds, and replaces any user home-directory prefix in `game_dir` / `checkpoint_prefix` with `<home>` (expanded automatically by `branch --list`).
- **`league-eval seed-block --seats <seats.json> --seeds <n1,n2,...> [--arm <off|control|on>] [--communication <talk|silent>] [--turns <1..=32>] [--table-id-base <id>] [--block-seed <n>] [--allow-vm-host <host>] [--init-turn0] [--bot-tie-seed <u64>] --out <dir>`**
  - Validates the 4-seat specification (`INVALID_EVAL_SEAT_COUNT`, `UNSUPPORTED_FILE_SEAT_MODEL`, `BASELINE_REQUIRES_TALK`, and `EVAL_THINK_STRIPPING_FORBIDDEN`), derives a deterministic 4×4 Latin square per layout seed (`PolicyChaChaRng` keyed by SHA-256 of `SEED_BLOCK_RNG_DOMAIN`, `block_seed`, and `seed`) so every entrant occupies every table seat `[0..=3]` once while keeping `table_guilds` fixed, validates every rotated `<out>/seeds/seed-<n>/rot-<0..3>.seats.json`, optionally initializes the master Turn-0 save/seal in `turn0/` and forks 4 duplicate Turn-0 checkpoints into `seeds/seed-<n>/rot-<r>` when `--init-turn0` is passed (keyed by `--bot-tie-seed <u64>` or OS CSPRNG by default), and writes write-once `<out>/seed_block_manifest.json` linking each block's duplicate `turn0` directory (keeping `D5`'s single-state `branch` workflow separate from full-season rotational blocks).
- **`league-eval report --branches <dir>... [--joined <joined_decisions.json>] [--seed-block <file>] [--bootstrap-seed <u64>] [--bootstrap-samples <n>] [--format <text|json>] [--out <dir>] [--out-json <file>] [--out-text <file>]`**
  - Discovers non-voided and voided leaf branch outcomes (`outcome.json` + companion `manifest.json` + root `branch_summary.json` / `manifest.json`) across homogeneous `talk` or `silent` `--branches` directories (`MIXED_COMMUNICATION_CONDITIONS` on mixed inputs), reconciles per-arm voided-game counts (`MODEL_SEAT_REGENT_INTERVENTION`) excluding voided outcomes from valid metrics, optionally joins unblinded `joined_decisions.json` rows (dropping pre-screened and degenerate flat sets cleanly for `ev_total_equity` and `score_norm`) and `--seed-block <file>` (`seed_block_manifest.json` for `(seed, rotation)` Latin-square coverage reporting), aggregates paired state differences into one cluster mean per independent table layout seed, computes exact `2^G` (when `1 <= G <= 20`, seeded Monte Carlo otherwise) two-sided paired sign-flip p-values over seeds alongside seeded studentized cluster bootstrap `95%` confidence intervals (`B = 10,000` default, `--bootstrap-samples`), records per-arm `ReportArmSummary` telemetry (`n_schema_commit_recoveries`, `refusal_counts: RefusalCodeCounts`, and partitioned `no_reply` sub-reason counters `n_no_reply_schema_invalid`, `n_no_reply_wrong_round`, and `n_no_reply_transport_or_blank`), and renders both canonical sorted-key JSON and aligned plain-text tables (`render_report_text`, including `schema_cmt` in `ARMS & VOIDED GAMES` and the `REFUSALS & NO_REPLY BREAKDOWN` table with `no_reply`, `nr_schema`, `nr_wrong_rnd`, `nr_transport`, `act_inv`, `talk_inv`, `schema_inv`, `wrong_part`, `msg_rcpt`, and `bundle_rej`) without overwriting existing output files.

### Serving Manifest Startup Andons, Environment Snapshot & Decision Telemetry

Whenever any evaluated seat (`play`) or focal seat (`branch`) uses a `Model` backend, `--serving-manifest <path>` is required (`MISSING_SERVING_MANIFEST`, `exit 1`). Validation runs at startup before creating output directories or sending HTTP requests.

#### Runnable Configuration Examples

**1. Evaluation Mode `seats.json` (`local` seat + scripted `file` seats, 4 seats total):**

```json
{
  "seats": [
    {
      "guild": "Saltworks",
      "backend": "local",
      "base_url": "http://127.0.0.1:8080",
      "model": "Qwen3-32B-Q4_K_M",
      "temperature": 0.2,
      "max_output_tokens": 2048,
      "timeout_secs": 180,
      "max_gpu_secs_per_call": 185,
      "tool_call_id_format": "auto",
      "reasoning": {
        "effort": "medium",
        "budget_tokens": 1024,
        "local_reasoning_budget_key": "reasoning_budget_tokens",
        "chat_template_kwargs": {
          "enable_thinking": true
        },
        "exclude_from_transcript": false
      }
    },
    { "guild": "Weavers", "backend": "file", "model": "ClubBot" },
    { "guild": "Smiths", "backend": "file", "model": "ClubBot" },
    { "guild": "Vintners", "backend": "file", "model": "ClubBot" }
  ]
}
```

- `tool_call_id_format`: `"auto"` (default; normalizes Mistral-family models to `[A-Za-z0-9]{9}` wire IDs), `"9char_alnum"` (always normalize), or `"verbatim"` (never rewrite).
- `reasoning.local_reasoning_budget_key`: defaults to `reasoning_budget_tokens` on `llama_server` (and `thinking_token_budget` in Play mode for vLLM); omit or set explicitly to override the wire field name.
- `reasoning.exclude_from_transcript`: **must be `false`** (or `reasoning` omitted) in Evaluation Mode (`EVAL_THINK_STRIPPING_FORBIDDEN`).

**2. Minimal `llama_server` `--serving-manifest` JSON (`serving-manifest.json`):**

```json
{
  "engine": "llama_server",
  "server_version": "b11433",
  "server_build_commit": "0123456789abcdef",
  "server_info_provenance": "operator_supplied",
  "model": {
    "filename": "Qwen3-32B-Q4_K_M.gguf",
    "quant": "Q4_K_M",
    "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
    "chat_template_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
    "thinking_start_tag": "<think>",
    "thinking_end_tags": ["</think>"],
    "provenance": "operator_supplied"
  },
  "machine": {
    "gpu_name": "NVIDIA RTX 5090",
    "gpu_uuid": "GPU-00000000-0000-0000-0000-000000000000",
    "gpu_driver": "570.00",
    "cuda_runtime_version": "12.8",
    "vram_mib": 32768,
    "os_build": "Ubuntu 24.04",
    "provenance": "operator_supplied"
  },
  "server_settings": {
    "parallel_slots": 1,
    "batch_size": 2048,
    "ubatch_size": 512,
    "kv_unified": false,
    "flash_attn": true,
    "cache_type_k": "f16",
    "cache_type_v": "f16",
    "speculative_decoding": "none",
    "ctx_size": 32768,
    "ctx_shift": false,
    "threads": 16,
    "jinja": true,
    "reasoning_mode": "on",
    "default_reasoning_budget": 1024,
    "reasoning_budget_message": "",
    "provenance": "operator_supplied"
  },
  "cache_settings": {
    "per_request_cache_prompt": false,
    "no_cache_prompt_flag": true,
    "cache_ram_mib": 0,
    "cache_idle_slots": false,
    "provenance": "operator_supplied"
  },
  "sampling": {
    "temperature": 0.2,
    "top_k": 40,
    "top_p": 0.95,
    "min_p": 0.05,
    "repeat_penalty": 1.0,
    "presence_penalty": 0.0,
    "frequency_penalty": 0.0,
    "seed": 7,
    "stop_sequences": [],
    "max_tokens": 2048,
    "sampler_order": ["top_k", "top_p", "min_p", "temperature"],
    "provenance": "operator_supplied"
  }
}
```

#### Stage 2 Local-Model Serving Profiles and Diagnostics Triage

Stage 2 local-GPU evaluations target `llama-server` (`llama.cpp` `b12969` with `--jinja`) so template rendering, `POST /tokenize` byte accounting, tool calling, and `SCHEMA_COMMIT` GBNF constrained decoding run deterministically without hidden prompt caching or slot sharing.

##### Verified Deterministic Flags (`llama-server b12969 --jinja`)

```bash
llama-server \
  -m /path/to/<Model>-Q4_K_M.gguf \
  -ngl 99 -np 1 -c 24576 -fa on -ctk q8_0 -ctv q8_0 \
  -b 2048 -ub 512 --cache-ram 0 --no-cache-prompt \
  --no-cache-idle-slots --no-context-shift --jinja
```

- **Slot & cache isolation (`-np 1 --cache-ram 0 --no-cache-prompt --no-cache-idle-slots --no-context-shift`):** Matches `server_settings.parallel_slots: 1` (`PARALLEL_SLOTS_EXCEEDED`), `server_settings.ctx_shift: false`, and `cache_settings` (`cache_ram_mib: 0`, `per_request_cache_prompt: false`, `no_cache_prompt_flag: true`, `cache_idle_slots: false`; otherwise refused with `PREFIX_CACHE_ENABLED`).
- **Context & KV quantization (`-c 24576 -fa on -ctk q8_0 -ctv q8_0 -b 2048 -ub 512`):** Keeps `24k` context windows and multi-round tool transcripts within GPU VRAM while preserving deterministic flash-attention batching.
- **Template & sampling defaults (`--jinja`):** Required so `POST /apply-template` preflight and `tool_calls` formatting succeed (`PROMPT_TEMPLATE_FAILED` if omitted). Pair with deterministic `serving-manifest.json` `sampling` defaults (`temperature` `0.0`–`0.2`, `top_k: 40`, `top_p: 0.95`, `min_p: 0.05`, `repeat_penalty: 1.0`, fixed `seed`, and `sampler_order: ["top_k", "top_p", "min_p", "temperature"]`). Add `--reasoning on --reasoning-budget-message ""` when serving thinking models with `reasoning.budget_tokens`.

##### Per-Model `seats.json` Profiles & Output Token Sizing

| Model (`Q4_K_M` GGUF) | `tool_call_id_format` | Recommended `max_output_tokens` & Timeouts | Serving Notes |
|---|---|---|---|
| `Qwen2.5-7B-Instruct-GGUF` | `"auto"` | `max_output_tokens: 1024`–`2048`, `timeout_secs: 120`, `max_gpu_secs_per_call: 125` | Fast baseline; omit `reasoning` unless evaluating a thinking variant. |
| `Granite-3.3-8B-Instruct-GGUF` (`granite-3.3-8b-instruct`) | `"auto"` | `max_output_tokens: 1024`–`2048`, `timeout_secs: 120`, `max_gpu_secs_per_call: 125` | Passes `POST /apply-template` tool probes cleanly with `--jinja`. |
| `Qwen2.5-14B-Instruct-GGUF` | `"auto"` | `max_output_tokens > 1024` (e.g. `2048`), `timeout_secs: 180`–`240`, `max_gpu_secs_per_call >= timeout_secs + 0.05`; optional `tool_round_max_output_tokens` / `schema_commit_max_output_tokens` | Size timeouts and token budgets for `--cache-ram 0` re-prefill across tool rounds (`response_format` omitted) plus `SCHEMA_COMMIT` finalization. |
| `Mistral-Nemo-Instruct-2407-GGUF` | `"9char_alnum"` | `max_output_tokens: 1024`–`2048`, `timeout_secs: 120`, `max_gpu_secs_per_call: 125` | Pin `"9char_alnum"` explicitly so 4-message multi-turn `POST /apply-template` preflight (`call_preflight_1`) passes regardless of model filename slug. |

Optional per-round output token caps on `"backend": "local"` entries in `seats.json` (`>= 1`; `0` and non-`local` usage are rejected at startup):

- `tool_round_max_output_tokens`: overrides `max_output_tokens` when `tools` are attached on an intermediate tool-calling round (leaves `max_output_tokens` unchanged when omitted).
- `schema_commit_max_output_tokens`: overrides `max_output_tokens` specifically on `trigger: "schema_commit"` finalization rounds so constrained JSON emission does not clip under `finish_reason == "length"`.

Example `local` seat delta for `Qwen2.5-14B-Instruct-GGUF`:

```json
{
  "guild": "Saltworks",
  "backend": "local",
  "base_url": "http://127.0.0.1:8080",
  "model": "Qwen2.5-14B-Instruct-Q4_K_M",
  "temperature": 0.2,
  "max_output_tokens": 2048,
  "tool_round_max_output_tokens": 1024,
  "schema_commit_max_output_tokens": 2048,
  "timeout_secs": 180,
  "max_gpu_secs_per_call": 185,
  "tool_call_id_format": "auto"
}
```

##### Schema `r3` (`SchemaProfile::Discriminated`) & Per-Item `market_actions[i]` Isolation

- **Discriminated `market_actions.items` (`oneOf`) schema (`SchemaProfile::Discriminated`, `r3`):** In `v0.5.2`, `league-eval` pulls `market_actions.items` directly from `league-relay`'s shared `r3` discriminated builder (`--schema-profile discriminated`) as a Draft-07 `oneOf` array (`10` `MarketAction` variants in `talk`, `9` in `silent` omitting `record_intent_pledge` and `create_escrow.condition_hash`). Each branch pins `"action_kind": {"type": "string", "enum": ["<variant>"]}`, exact per-variant `required` fields, variant-scoped `properties`, and `"additionalProperties": false` with zero `$ref` recursion so both `llama-server b12969` GBNF `json_schema_to_grammar` and `league-relay`'s validator reject malformed action shapes during `response_format` and `SCHEMA_COMMIT` rounds, while keeping `bundle` byte-identical to `r2` and `r1`/`r2` sealed history untouched.
- **Per-item `market_actions[i]` validation isolation (`parse_refused_market_actions` / `invalid_market_actions`):** In `act` rounds, whole-reply guards (`wrong_part_refusals`, `ACT_REPLY_HAS_MESSAGES`, `TALK_REPLY_HAS_ORDERS`, `silent` forbidden keys, invalid `bundle`, missing `market_actions`/`bundle`, and invalid top-level JSON) still refuse the entire reply. Individual malformed elements `market_actions[i]` are isolated into `invalid_market_actions` (`InvalidMarketActionDiagnostic`) rather than wiping valid sibling `market_actions` or valid `bundle` orders, and are recorded via `parse_refused_market_actions` in `EvalDecisionRecord` and `league-eval report`.

##### Report Diagnostics (`ARMS`, `REFUSALS & NO_REPLY BREAKDOWN`, & `LATENCY & TOKEN DIAGNOSTICS`)

Use `league-eval report` text and JSON tables to separate transport/budget failures from schema or game-rule errors:

| Table / Field | Meaning | Root Cause & Tuning Action |
|---|---|---|
| `schema_cmt` (`ARMS & VOIDED GAMES`) | `SCHEMA_COMMIT` fallback recoveries (`n_schema_commit_recoveries`) | Model finished tool rounds without valid constrained JSON or timed out before committing. Check `schema_commit_max_output_tokens`, `timeout_secs`, and `SchemaProfile::Discriminated` (`r3`). |
| `no_reply` (`nr_schema` + `nr_wrong_rnd` + `nr_transport`) | Partition of all valid `no_reply` outcomes | Sum must equal `no_reply`; triage by the three sub-columns below. |
| `nr_schema` | `no_reply` subset coded `REPLY_SCHEMA_INVALID` / `parse_failure` | Unparseable or schema-invalid final reply; inspect `n_finish_reason_length` and raise `schema_commit_max_output_tokens` / `max_output_tokens`. |
| `nr_wrong_rnd` | `no_reply` subset with wrong-round payload in discarded reply | Model emitted orders in `talk` or messages in `act` before failing delivery; inspect `--wrapper` instruction compliance. |
| `nr_transport` | `no_reply` subset from HTTP/transport error, `timeout_secs` (`LATE_DISCARDED`), or blank/thinking-only reply | Raise `timeout_secs` + `max_gpu_secs_per_call` or inspect `llama-server` health and VRAM headroom. |
| `act_inv` | `ACT_REPLY_INVALID` across all valid outcomes | Malformed `act` envelope, invalid `bundle`, or `silent` forbidden-key violation; inspect `decisions/*.json` (`parse_refused_market_actions` / `invalid_market_actions` vs whole-reply failure). |
| `talk_inv` | `TALK_REPLY_INVALID` across all valid outcomes | Malformed `talk` envelope or `> 3` messages; inspect `raw_reply` and `n_finish_reason_length`. |
| `schema_inv` | `REPLY_SCHEMA_INVALID` across all valid outcomes (superset of `nr_schema`) | Check `--jinja` on `llama-server b12969`, `response_format` GBNF compatibility, and output token clipping. |
| `wrong_part` | `TALK_REPLY_HAS_ORDERS` + `ACT_REPLY_HAS_MESSAGES` across all valid outcomes | Cross-round confusion (preflight stop line `> 5%`); tighten round discipline or exclude non-compliant model. |
| `msg_rcpt` | `MESSAGE_RECIPIENT_INVALID` count | Unknown or self-addressed `to` guild in `messages[]` (bad message dropped, valid siblings delivered); check guild names in wrapper. |
| `bundle_rej` | `n_bundle_rejections` / `refused_bundles` | Valid reply envelope whose `SealedOrderBundle` failed engine legality; compare `--arm off`/`control` vs `--arm on` preview usage. |
| `LATENCY & TOKEN DIAGNOSTICS` (`turn`, `tool_followup`, `schema_commit`, `n_finish_reason_length`) | Per-decision latency (`mean_wall_secs`, `p95_wall_secs`, `mean_wall_secs_delivered`, `mean_wall_secs_no_reply`, `mean_attempts`) plus per-trigger call counts, tokens, latency from `relay/calls.jsonl`, and HTTP `200` `finish_reason == "length"` count | Quantifies `--cache-ram 0` re-prefill overhead on `tool_followup` / `schema_commit` rounds; any `n_finish_reason_length > 0` signals `tool_round_max_output_tokens`, `schema_commit_max_output_tokens`, or `max_output_tokens` truncation. |

#### Startup Andon Troubleshooting

| Failure Code | Cause | Fix / Required Flags |
|---|---|---|
| `MISSING_SERVING_MANIFEST` | `--serving-manifest <path>` omitted (or `server_version` / `chat_template_sha256` invalid) with a `Model` seat | Pass `--serving-manifest /path/to/serving-manifest.json` with non-empty `server_version` and valid 64-hex `chat_template_sha256` (if supplied). |
| `PARALLEL_SLOTS_EXCEEDED` | `server_settings.parallel_slots != 1` | Launch `llama-server` with `-np 1` (`--parallel 1`) and set `"parallel_slots": 1`. |
| `REASONING_BUDGET_MESSAGE_FORBIDDEN` | `server_settings.reasoning_budget_message` is non-empty (injects hidden text ahead of the model) | Launch `llama-server` with `--reasoning-budget-message ""` and set `"reasoning_budget_message": ""`. |
| `UNENFORCEABLE_REASONING_BUDGET` | `reasoning.budget_tokens` is set on a `local` seat without enforceable `llama_server` settings | Ensure `engine: "llama_server"`, `llama-server` launched with `--jinja --reasoning on --reasoning-budget-message ""`, manifest sets `jinja: true`, `reasoning_mode: "on"`, `reasoning_budget_message: ""`, non-empty `model.thinking_start_tag` & `model.thinking_end_tags`, `budget_tokens <= i32::MAX`, `effort != "none"`, and `seats.json` sets `"chat_template_kwargs": {"enable_thinking": true}`. |
| `PREFIX_CACHE_ENABLED` | Any prompt/prefix cache layer is enabled | Launch `llama-server` with `--no-cache-prompt --cache-ram 0 --no-cache-idle-slots` and set `per_request_cache_prompt: false`, `no_cache_prompt_flag: true`, `cache_ram_mib: 0`, `cache_idle_slots: false` (or `enable_prefix_caching: false` for `vllm` with `--no-enable-prefix-caching`). |
| `PROMPT_TEMPLATE_FAILED` | `POST /apply-template` preflight or per-call render returned HTTP error or empty output (common with Mistral Jinja 9-char ID check) | Ensure `llama-server` runs with `--jinja`; if a multi-turn tool probe fails on `call_preflight_1`, set `"tool_call_id_format": "9char_alnum"` in `seats.json` (look for the tailored hint in `stderr`). |
| `PROMPT_TEMPLATE_MISMATCH` | Two consecutive `POST /apply-template` calls with identical inputs produced different bytes | Check server template state and disable non-deterministic template hooks or caching before re-running. |
| `INVALID_CRATE_GIT_SHA` | Binary built outside git or with stale/missing `LEAGUE_EVAL_GIT_SHA` | Rebuild `league-eval` inside a clean git checkout (`cargo build --release -p league-eval --locked`) so `build.rs` embeds live `HEAD`. |
| `DIRTY_GIT_WORKTREE` | Uncommitted tracked/untracked edits in the repo worktree at startup | Commit, stash, or clean uncommitted changes (`git status --porcelain` must be empty) before running `league-eval`. |
| `MISSING_REPLY_TELEMETRY` | HTTP `200` non-late reply lacked `choices[0].logprobs.content[].id` or exact 5-entry `top_logprobs` (or `prompt_token_ids`) | Ensure `llama-server` supports `logprobs: true`, `top_logprobs: 5`, and `POST /tokenize` (do not use `--mock-dir` without logprob fixtures when testing telemetry). |
| `MISSING_MODEL_SHA256` / `MISSING_GPU_NAME` / `INVALID_GPU_UUID_SHA256` | Missing/malformed `model.filename`, 64-hex `model.sha256`, `machine.gpu_name`, or `machine.gpu_uuid` / `gpu_uuid_sha256` | Populate `model.filename`, 64-hex `model.sha256`, `machine.gpu_name`, and `machine.gpu_uuid` (hashed at load, never stored raw). |
| `EVAL_THINK_STRIPPING_FORBIDDEN` | Seat configured `"exclude_from_transcript": true` | Set `"exclude_from_transcript": false` (or omit `reasoning`) in `seats.json`. |

#### Manifest Validation Rules & Environment Snapshot

- **Slots & Reasoning Budget:**
  - Enforces `server_settings.parallel_slots == 1` (`PARALLEL_SLOTS_EXCEEDED`). Records `server_settings.jinja`, `server_settings.reasoning_mode` (`--reasoning`, `llama.cpp` `b11433` `tools/server/server-context.cpp:1594-1597`), `server_settings.default_reasoning_budget` (`--reasoning-budget`, `tools/server/server-common.cpp:1458`), and `server_settings.reasoning_budget_message` (`--reasoning-budget-message`, `tools/server/server-common.cpp:1465`).
  - Refuses unconditionally at startup (`REASONING_BUDGET_MESSAGE_FORBIDDEN`, `exit 1`, zero model calls, no override flag) whenever `server_settings.reasoning_budget_message` is non-empty because it injects words in front of the model.
  - When any Local seat sets `reasoning.budget_tokens`, `league-eval` selects `reasoning_budget_tokens` by default on `engine == llama_server` (`tools/server/server-common.cpp:1455-1456`) via `local_reasoning_budget_key_for_manifest` while Play mode stays byte-identical on `thinking_token_budget` for vLLM — unless the seat's `seats.json` `reasoning.local_reasoning_budget_key` explicitly overrides the wire key (`[A-Za-z_][A-Za-z0-9_]*`, non-colliding with standard wire fields, free of `"scratchpad"`/`"note"` confusables; forbidden on `openrouter` and `file` seats).
  - Refuses at startup (`UNENFORCEABLE_REASONING_BUDGET`, `exit 1`, zero model calls) unless `engine == llama_server`, `server_settings.jinja == true` (`tools/server/server-context.cpp:1596`), `server_settings.reasoning_budget_message` is present and empty (`""`; non-empty refuses unconditionally via `REASONING_BUDGET_MESSAGE_FORBIDDEN`), `server_settings.reasoning_mode` is present (non-blank and not `"off"`/`"none"`), non-empty `model.thinking_start_tag` and `model.thinking_end_tags` are present, `budget_tokens <= i32::MAX` (`tools/server/server-schema.cpp:387-389`), `effort != "none"` (`tools/server/server-common.cpp:1414-1418`), and the seat explicitly sets `chat_template_kwargs.enable_thinking: true` (`tools/server/server-common.cpp:1404-1411`; when no seat sets `reasoning.budget_tokens`, absent `server_settings.reasoning_mode` and absent `server_settings.reasoning_budget_message` remain permitted). The manifest's `model.thinking_start_tag` and `model.thinking_end_tags` remain recorded operator data (`common/chat.cpp:1357-1364`, `common/sampling.cpp:315`, `common/reasoning-budget.cpp:215-260`, `tools/server/server-common.cpp:1461`) and are **not** proof that the server bound the budget.
- **Prompt-Cache Controls:** Requires all three `llama-server` prompt-cache layers off (`cache_settings.per_request_cache_prompt == false`, `cache_ram_mib == 0`, `cache_idle_slots == false`, paired with `no_cache_prompt_flag` recording), or `cache_settings.enable_prefix_caching == false` on `vllm` (`PREFIX_CACHE_ENABLED`, recording `determinism_status: "not shown bit-exact"` until verified).
- **Model & Hardware Digests:** Requires non-empty 64-hex `model.sha256` (`MISSING_MODEL_SHA256`), optional 64-hex `model.chat_template_sha256`, non-empty `machine.gpu_name` (`MISSING_GPU_NAME`), and raw `machine.gpu_uuid` hashed immediately via SHA-256 to `gpu_uuid_sha256` without ever writing the raw UUID to `manifest.json` (`INVALID_GPU_UUID_SHA256`); hash and JSON parse errors name the failing field or `line N, column M` without echoing raw input values.
- **Secret & Home-Path Scrubbing:** Scrubs all free-text manifest fields and kept environment values for user home paths (including `,`, `(`, `[` prefixes, `,`, `)`, `]` suffixes, and WSL paths such as `/mnt/<drive>/Users/<name>`, while keeping sibling usernames untouched) and documented provider token shapes with minimum length floors (`hf_` + `>=30` alphanumeric per <https://huggingface.co/docs/hub/security-tokens>, `ghp_` + `>=36` alphanumeric and `github_pat_` + `>=22` alphanumeric + `_` + `>=20` alphanumeric per <https://docs.github.com/en/code-security/secret-scanning/introduction/supported-secrets-for-secret-scanning>, `sk-or-v1-` + `>=64` hex digits per <https://openrouter.ai/docs/api/reference/authentication>, `sk-(proj|svcacct|admin|live|test)-` + `>=16` `[A-Za-z0-9_-]` and legacy `sk-` + `>=20` alphanumeric per <https://platform.openai.com/docs/api/reference/authentication>, plus `Bearer `, `token=`, `api_key=`, `secret=`, `password=`, `auth=`), leaving short path segments such as `/data/hf_models/x.gguf` or `hf_hub` untouched and refusing control characters, raw `GPU-`/`MIG-` IDs, or un-scrubbable values (`UNSAFE_MANIFEST_VALUE`).
- **Provenance, Git Cleanliness, & Env Snapshot:** Records `MetadataProvenance` (`server_reported` vs `operator_supplied`) across engine, model, machine, server, cache, and sampling sections, verified `crate_git_sha` (worktree-aware `build.rs` `rerun-if-changed` across `git-dir` + `git-common-dir`, recording `""` outside git and checked via `resolve_verified_crate_git_sha` against live `git rev-parse HEAD` and `git status --porcelain`, refusing missing/`""`/`"unknown"`/stale values with `INVALID_CRATE_GIT_SHA` and uncommitted changes with `DIRTY_GIT_WORKTREE`), all wording/wrapper/schema SHA-256 digests (`wording_digests`), and `serving_env_snapshot` capturing `LLAMA_*`, `CUDA_*`, `GGML_*`, and `VLLM_*` environment variables minus secret-named keys (`KEY`, `TOKEN`, `SECRET`, `PASS`, `AUTH`) while hashing `CUDA_VISIBLE_DEVICES` and any env value containing `GPU-`/`MIG-` under `<KEY>_sha256` without verbatim output.

#### Control Arm (`v2_control_2026_11_22_r2`) & Eval-Only Wire Behavior

- **Control arm (`draft_turn_orders`):** Passing `--arm control` attaches `draft_turn_orders`, running the same `preview_seat_bundle` call as `on` against `day-DD-act-<Guild>.preview-state.json`, discarding the projection, and reporting bundle structure errors, refused market actions, and ineligible checks in `"status": "refused"` JSON — while swaps, bounced checks, converter/project clamping, and escrow outcomes are shown only by `on` — or `"Draft recorded. The orders are allowed; nothing was simulated or submitted."` on clean `role: "tool"` messages (**preview vs legality check only**).
- **Tool call budget & `schema_commit` finalization:** In Eval mode (`config.eval_mode == true`), both `control` and `on` omit `tools` on the request after call 3. On `BackendKind::Local` (`llama-server`, which forbids combining `response_format`/`json_schema` with `tools` in one request), rounds that carry `tools` omit `response_format` on the wire while retaining client-side validation and executing at most one `trigger: "schema_commit"` finalization round (`tools: None`, `response_format: Some(...)`, preserving prior `tool_history` with zero added prompt wording, recording intermediate outcome `"SCHEMA_COMMIT"` and never masking wrong-round `ACT_REPLY_HAS_MESSAGES` replies) if `is_local_schema_commit_eligible` matches (`structured output invalid JSON`, `structured output failed schema`, `structured output missing required`, `"empty reply after thinking tags"`, `"empty reply with reasoning"`, `"finish_reason=length"`, or `"timeout"`).
- **`tool_calls` argument & ID normalization on `Local`:** Any echoed `tool_calls[].function.arguments` on `BackendKind::Local` that fails to parse as a JSON object is substituted with `"{}"` on the echoed wire message (preserving verbatim raw arguments in `tool-round-N.json` and returning `MALFORMED_TOOL_CALL` in the tool response). `seat_uses_9char_alnum_tool_call_id(seat)` governs `tool_call_id` normalization via `seats.json`'s `tool_call_id_format` (`"auto"` [default], `"9char_alnum"`, or `"verbatim"`, forbidden on `openrouter` and `file` seats): `"9char_alnum"` always normalizes echoed `tool_calls[].id` and `tool`-role `tool_call_id` on the wire to unique `[A-Za-z0-9]{9}` IDs (`normalize_local_wire_tool_call_id_unique`), `"verbatim"` preserves scrubbed upstream `tool_call_id`s verbatim on the wire, and `"auto"` normalizes only when `model_requires_9char_alnum_tool_call_id(seat.model)` matches Mistral-family tokens (`mistral`, `ministral`, `mixtral`, `codestral`, `devstral`, `pixtral`, `mathstral`, `nemo`) — while `tool-round-N.json` keeps `calls[].id` verbatim and sets optional `wire_id` only when scrubbed `wire_id != scrubbed id`. Malformed tool calls missing a non-empty `id` drop the entire batch (including valid siblings) via `EvaluatedCall::DeliveryFailure` (`MALFORMED_TOOL_CALL`) without synthesizing an ID (Play mode retries the original prompt once on `"harness"`; Eval mode stops at attempt 1 as `NO_REPLY`).
- **Startup template preflight & per-call determinism checks:** At startup for `control` and `on` on `BackendKind::Local` seats, `league-eval` `play` and `branch` run `preflight_local_tool_templates_for_seats` (deduplicating probes via `PreflightProbeKey` over `(tokenize_url, endpoint_url, model, reasoning_key, effective_reasoning_key, tool_call_id_format, arm)` and honoring per-seat `reasoning.local_reasoning_budget_key` in preflight payloads, sending an initial tool-enabled `POST /apply-template` probe and a synthetic 4-message multi-turn `tool_calls`/`tool_call_id` probe, resolving `effective_requires_9char` from `local.tool_call_id_format` to normalize `PREFLIGHT_RAW_TOOL_CALL_ID` (`"call_preflight_1"`), running a secondary 9-char alphanumeric `/apply-template` diagnostic probe when `!effective_requires_9char` and the raw probe fails — emitting a tailored remediation hint recommending `"tool_call_id_format": "9char_alnum"` in `seats.json` if the 9-char probe succeeds — and failing fast with `PROMPT_TEMPLATE_FAILED` on error or empty output). Each `BackendKind::Local` call first invokes `POST /apply-template` twice with identical inputs (`double_apply_template_byte_equal` — refusing mismatch with `PROMPT_TEMPLATE_MISMATCH` and failing/missing endpoints with `PROMPT_TEMPLATE_FAILED`) and then `POST /tokenize` with `add_special: true` and `parse_special: true` (`PROMPT_TOKENIZE_FAILED` on error/invalid array), storing `prompt_token_ids_sha256`, `prompt_token_ids_count`, `prompt_token_ids_source: "server_tokenize"`, and `prompt_token_ids_template_check: "double_apply_template_byte_equal"` on `SavedHttpReplyRecord` while emitting `"cache_prompt": false`, `"logprobs": true`, `"top_logprobs": 5` on `/v1/chat/completions` (omitting `return_tokens` and `return_token_ids`, and leaving Play-mode requests completely unchanged with zero `/apply-template` or `/tokenize` calls).

#### Per-Decision Telemetry (`EvalDecisionRecord`)

Records summed `prompt_tokens`, `completion_tokens`, `wall_secs`, `tool_calls_used`, `schema_commit_recoveries` (`u32` from `RoundAttemptDiagnostics::schema_commit_rounds`, omitted via `skip_serializing_if` when zero), `parse_failure`, `refused_market_actions`, `refused_bundle_legs`, checked accepted-action counts (`cleared_non_empty_actions`, failing closed with `INVALID_ACTION_COUNT` if refused actions exceed submitted actions), canonical bundle SHA-256 digests (`intermediate_bundle_sha256s` across accepted `draft_turn_orders` / `preview_turn_orders` calls), fail-closed `/tokenize` prompt digests (`prompt_token_ids_sha256s`, `prompt_token_ids_source: "server_tokenize"`, `prompt_token_ids_template_check: "double_apply_template_byte_equal"` checked equal to `usage.prompt_tokens` or failing with `PROMPT_TOKEN_COUNT_MISMATCH`), chosen `choices[0].logprobs.content[].id` `reply_token_ids`, and exact 5-entry candidate `reply_top_logprobs` on every HTTP `200` non-late non-error reply (`MISSING_REPLY_TELEMETRY`), plus `ClubBot::decide_full_turn` baselines.

### Reply Contract & Pinned Wording (`v2_eval_reply_2026_11_21_r1`)

- **Seat views (`to-seat/`):** `to-seat/day-DD-<round>-<Guild>.md` is rendered in exact order (`eval_talk_instruction` / `eval_act_instruction`, blank line, `eval_state_intro`, blank line, `serde_json::to_string_pretty` `2`-space pretty JSON of the seat's full `SeatObservation`, newline). For model seats in `--arm on` and `--arm control`, `day-DD-act-<Guild>.preview-state.json` holds `PublicPreviewState` — the strict public subset required by `league-relay --preview-tool <on|control>` (omitting `own_mandate`, `eval_vrf_pubkey`, forecasts, hints, and duplicate receipts). Every `act` seat receives `day-DD-act-<Guild>.negotiation.json` carrying `eval_batna` plus delivered whispers.
- **Unified reply schema (`v2_eval_reply_2026_11_21_r1` + `r2`):** One schema per game (`messages` max 3, `market_actions`, `bundle`, plus `notes` on note-keeping local seats) accepted by `league-relay`'s `ResponseFormatConfig::from_json_str`.
- **Relay behavior, strict parsing, & refusal codes:**
  - *Eval-mode gating & `exclude_from_transcript` refusal:* Both `league-eval` (`validate_eval_seats_file`) and `league-relay` (`TurnConfig::with_eval_mode(true)`) refuse `reasoning.exclude_from_transcript: true` at setup with `EVAL_THINK_STRIPPING_FORBIDDEN`. Every `league-eval` `play` and `branch` round sets `TurnConfig::with_eval_mode(true)` (Play mode keeps `eval_mode: false` and remains byte-for-byte unchanged, verified for both `--preview-tool off` and `--preview-tool on` including whole-byte masked `relay/calls.jsonl` checks).
  - *Single-attempt execution & sidecar persistence:* In Eval mode, `league-relay` leaves `<think>` blocks unstripped, validates against `response_format`, runs attempt `1` only (the single `harness` re-send is disabled so a failed first attempt ends the round immediately with `NO_REPLY`), and persists raw HTTP reply sidecars (`relay/seats/*.http-reply-round-*`) and discarded reply sidecars (`relay/seats/*.discarded-round-*`) with their SHA-256 digests in `relay/calls.jsonl` across `--arm off`, `--arm control`, and `--arm on`.
  - *Attempt diagnostics & `first_failure` locking:* `league-eval` reads `relay/calls.jsonl` (`read_round_attempt_diagnostics`, `driver.rs`) and the discarded sidecar into every `Model` `EvalDecisionRecord` (`attempts`, `failed_attempts`, `discarded_reply_path`, `discarded_reply_sha256`, and `raw_reply`), treating `"OK"`, `"TOOL_CALL"`, and `"SCHEMA_COMMIT"` (with `error: null`) as non-failed attempts, excluding `"RESERVED"` and `"CAP_REACHED"` rows from `attempts`, and ignoring reconciled `"RESERVED"` rows when locking `first_failure` onto the first actual failed call attempt so no later attempt or orphan marker masks an earlier refusal.
  - *Wrong-round classification, `WrongPartCounter`, & bundle refusals:* Wrong-round classification (`classify_wrong_round_from_raw_text`, `reply.rs`) runs inside `build_no_reply_record` (`driver.rs`) on **any** first failure that left a discarded reply sidecar — not only schema failures (for example, a `LATE_DISCARDED` `talk` reply carrying `market_actions` or `bundle` orders is coded `TALK_REPLY_HAS_ORDERS`): any JSON `talk` reply with non-empty `market_actions` or `bundle` is coded `TALK_REPLY_HAS_ORDERS`, and any JSON `act` reply with non-empty `messages` is coded `ACT_REPLY_HAS_MESSAGES`, counting toward `WrongPartCounter` (`> 5%` preflight stop line) even when the reply also failed schema or arrived late; only non-wrong-round schema/JSON failures become `REPLY_SCHEMA_INVALID`. On delivered replies, `league-eval` likewise decides wrong-round codes from the raw JSON object before order or message parsing, records `TALK_REPLY_INVALID` for malformed talk replies without orders and `ACT_REPLY_INVALID` for malformed act replies, embeds `MESSAGE_RECIPIENT_INVALID` in every invalid-recipient diagnostic (dropping only the offending message while valid siblings deliver), counts both `play` and `branch` replies (`branch_summary.json`), tracks `WrongPartCounter` (`records.rs`) with separate `delivered_wrong_part_refusals` and `no_reply_wrong_part_refusals` numerators (`wrong_part_rate_delivered = delivered_wrong_part_refusals / delivered_model_replies`, `wrong_part_rate_all_rounds = (delivered_wrong_part_refusals + no_reply_wrong_part_refusals) / total_model_rounds`, refusing any rate above `1.0` with `INVALID_WRONG_PART_RATE` instead of clamping), and records whole-bundle refusals (`RefusedBundleRecord { submitted_bundle, error_code, bad_leg_index: "leg not named" }`, incrementing `refused_bundles`).
