# Seat relay (`league-relay`)

`league-relay` sends one round (`talk` or `act`) of a market day to automated seats — either a keyless OpenAI-compatible `local` server on the VM (such as vLLM, capped in GPU-seconds via `--cap-gpu-secs`) or `openrouter` seats (gated behind `--live`, `--cap-credits`, and `OPENROUTER_API_KEY`) — records local transcripts, setup, and call metadata, and writes each seat's reply verbatim for the referee. Manual seats (such as Claude Code subagents) use the `file` backend and are reported without making any call.

No game directories or prompts live in this repository. Pass `--game-dir <dir>` pointing at an external folder for each game.

## Running one turn

### Local OpenAI-compatible VM transport (`backend: "local"`)

Local seats talk over HTTP to `/v1/chat/completions` and `/tokenize` at a configured `base_url` that must resolve to loopback (`127.0.0.0/8`, `[::1]`, or `localhost`) or a private RFC1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`) / IPv6 ULA (`fc00::/7`) address explicitly named with `--allow-vm-host <host>` and referenced by at least one `local` seat in `seats.json` (outside/public hosts, `0.0.0.0`/`::`, link-local `169.254.0.0/16` / `fe80::/10`, IPv4-mapped IPv6, and DNS hostnames are rejected, and `LocalOpenAiTransport` sets `proxy(None)` and `max_redirects(0)` so `HTTP_PROXY`/`ALL_PROXY` environment variables can never steer local traffic off the VM):

1. `--cap-gpu-secs <n>` sets the cumulative GPU-seconds ceiling for the game. Every `local` seat must configure `timeout_secs + 0.05 <= max_gpu_secs_per_call` (`LOCAL_TIMEOUT_MARGIN_SECS`), and post-call accounting clamps both `cost` and `charged_credits` to at most `max_gpu_secs_per_call` while recording raw `wall_secs` verbatim (and still flagging `COST_OVER_ESTIMATE` if an OS pause pushes `wall_secs > max_gpu_secs_per_call`) so a call running to its timeout can never exceed its pre-call reservation or push cumulative spend past `--cap-gpu-secs`. **Client wall-clock measurement note (`B-7`, `R2-B6`):** `--cap-gpu-secs` tracks client-observed HTTP `/v1/chat/completions` wall-clock seconds rather than server hardware profiler counters; when `k` seats execute concurrently against one shared local GPU server, their summed wall-clock seconds over-count elapsed server GPU time up to `k`-fold (fail-safe toward the cap), whereas if a client disconnects at `timeout_secs` and the server continues decoding tokens after socket close, that server-side tail is not visible in client `wall_secs` (under-counting), and lightweight `POST /tokenize` scratchpad checks are uncounted server CPU work outside `wall_secs` and `--cap-gpu-secs`.
2. **No API key may be passed:** `league-relay` refuses (`exit 1`) if `OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `VLLM_API_KEY`, or `LOCAL_API_KEY` (case-insensitively) is set in the environment, or if any key flag, URL credential, or seat-file key field is supplied, so keys never leak into VM logs;
3. Omit `--live` (which applies only to OpenRouter).

```sh
cargo run -p league-relay -- turn \
  --game-dir /path/to/colab-game-01 \
  --day 01 \
  --round talk \
  --seats /path/to/colab-game-01/seats.json \
  --wrapper /path/to/wrapper.md \
  --cap-gpu-secs 600
```

### OpenRouter transport (`backend: "openrouter"`)

Every live OpenRouter call requires three things together:

1. `--live` on the command line;
2. `--cap-credits <n>` setting the cumulative credit ceiling for the game;
3. `OPENROUTER_API_KEY` set in the process environment (never in a file or flag).

Without `--live`, `league-relay` refuses to touch OpenRouter even when `OPENROUTER_API_KEY` is set. A single game directory and `seats.json` cannot mix `local` (`gpu_seconds`) and `openrouter` (`credits`) seats.

`--game-dir <dir>` must point to an existing directory; if `<game-dir>` does not exist (or is not a directory), `league-relay` refuses immediately (`RelayError::Io`, `exit 2`, `code: "RELAY_IO"`) before creating `relay/` or any other path.

Only **one** `league-relay turn` may run against a `<game-dir>` at a time. At the start of `run_turn` (before any ledger read, side-file migration, or cap reservation), `league-relay` acquires an exclusive OS file lock on `<game-dir>/relay/turn.lock` (recording `pid=<pid> started_utc=<ts>`), captures that open handle's OS file identity (`dev` + `ino` on Unix; volume serial number + file index on Windows), and holds it until all turn writes — including the end-of-turn ledger flush or side-file write — have finished. Before every call goes out, `league-relay` checks `relay/turn.lock` identity, writes a durable pre-call reservation with a unique `reservation_id` at `max_cost_per_call` to `<game-dir>/relay/calls.reserved.jsonl` (under a short exclusive OS lock on `<game-dir>/relay/calls.side.lock`), and checks `relay/turn.lock` identity again before dispatching the call; if `relay/turn.lock` is deleted or replaced mid-turn, `league-relay` refuses further transport calls, finishes recording what was already spent, and exits `4` (`TurnLocked`, `code: "TURN_LOCKED"`, `retryable: true`), while any new run that took a replacement `turn.lock` already sees the old run's in-flight reservations on disk in `relay/calls.reserved.jsonl`. What still remains after this protection: (1) deleting or replacing the relay's own files (`relay/calls.reserved.jsonl`, `relay/calls.side.lock`, or a live `relay/calls.resv-<run_id>.lock`) breaks its guarantees — deleting `relay/calls.reserved.jsonl` or `relay/calls.side.lock` can lose an active reservation or side-file write and under-count spend, the same as deleting the ledger (`relay/calls.jsonl` or `relay/calls.pending.jsonl`), whereas deleting a live `relay/calls.resv-<run_id>.lock` makes a live reservation appear orphaned so a later run migrates it as `RESERVED` alongside the live run's final line (over-counting rather than under-counting); (2) if `relay/turn.lock` is deleted in the microsecond gap between `try_reserve`'s post-write identity check and the transport thread sending the request, that one already-reserved call still goes out before the old run exits `4` (`TurnLocked`; its `max_cost_per_call` reservation is already on disk, so `--cap-credits` still counts it); (3) `--cap-credits` can still be exceeded when an in-flight call spends more than its reserved `max_cost_per_call` (`COST_OVER_ESTIMATE`, bounded by `cost - max_cost_per_call` per in-flight seat; likewise, a reservation reconciled after a crash or `UNRECORDED_CHARGE` exit `2` charges `max_cost_per_call` because no post-call line could be recorded); and (4) on Windows an outside opener holding `relay/turn.lock` with no share flags causes a fail-safe `TurnLocked` exit `4` after recording spend and holding a side file without delete sharing makes atomic rename fail safe, an unreadable `relay/calls.resv-<run_id>.lock` keeps its reservation counted fail-safe until readable, 64-bit file indices on ReFS volumes are not guaranteed unique by the filesystem, and `--game-dir` must reside on local disk because OS file locks on some network filesystems hold only locally. A second concurrent run on the same `<game-dir>` refuses immediately (`TurnLocked`, `exit 4`, `code: "TURN_LOCKED"`) before making any transport call (note: on Windows `LockFileEx` prevents outside processes from reading `relay/turn.lock` while held — `os error 33` — so the refusal message cannot show the holder's `pid`/`started_utc` and reports that the lock is held by an active process). **Never delete `relay/turn.lock` or any file under `relay/`**: `league-relay` clears and unlocks `relay/turn.lock` on every controlled exit path (`0`, `1`, `2`, `3`, and `4`), and a leftover file after a hard kill (`SIGKILL`, `TerminateProcess`, crash, or power loss) is harmless because exclusivity is enforced by an OS kernel file lock (`File::try_lock`), which the kernel releases as soon as the dead process's file handles close so the next run takes over `relay/turn.lock` and reconciles any orphaned `relay/calls.reserved.jsonl` entries automatically without blocking.

### First turn (`--wrapper` as `role: "system"`) and `--memory-mode`

On a seat's first turn (when `<game-dir>/relay/seats/<Guild>.jsonl` has no completed turns), pass `--wrapper <path>`. `league-relay` sends that wrapper as a dedicated `role: "system"` message (`messages[0]`) and persists it as the leading `"system"` line of `<game-dir>/relay/seats/<Guild>.jsonl`.

Prompt memory delivery is controlled by `--memory-mode <snapshot|emc|full>` and locked in `<game-dir>/relay/setup.json` alongside `cost_unit`, `wording_arm`, `preview_tool`, `scratchpad`, `mixed_scratchpad_arm`, `response_schema_name` / `response_schema_sha256`, `non_pinned_model_facing_strings`, and per-seat `backend`, `scratchpad`, and `reasoning` pins (changing any of those mid-game on the same `--game-dir` is refused):

- **`snapshot` (default, ruled under C5 / `R2-B1`–`R2-B3` / `R3-A1`–`R3-B2` / `R4-B1`–`R4-B2`):** every turn sends bounded `[system, user]` messages containing the current turn's state snapshot. On `local` seats with a `--response-schema <path>` whose `"notes"` property is present, `<game-dir>/relay/seats/<Guild>.scratchpad.md` is included under `=== YOUR NOTES FROM EARLIER TURNS (AT MOST 500 TOKENS) ===` and capped at `500` (`MAX_SCRATCHPAD_TOKENS`) model tokens counted on the exact escaped text shown to the model (`R2-B2`) via the local server's `POST /tokenize` endpoint (`{"content": ..., "add_special": false, "parse_special": true}` per `llama.cpp` `b11433` `tools/server/server-context.cpp:5440-5479`, counting returned `tokens`); `"notes"` is automatically included in `schema.required` (`R3-B2`, so omitting `"notes"` in a reply fails structured validation and triggers `"harness"` -> `"NO_REPLY"` rather than silently keeping old notes), and the notes instruction appears **once**, solely in that schema field's pinned `description` (`"Notes for your next turn, replacing earlier notes (at most 500 tokens; empty string for none)."`), while relay prose states only `"Your notes from earlier turns are below (at most 500 tokens)."` Everything shown to the model uses the single name `"notes"` (`R3-A1`; internal identifiers such as `MAX_SCRATCHPAD_TOKENS`, `<Guild>.scratchpad.md`, and CLI flags remain operator-only). If `/tokenize` is unavailable on a note-keeping seat, `league-relay` refuses the turn rather than guessing; if returned notes' escaped shown text exceeds `500` tokens, the attempt is rejected (`outcome: "harness"` then `"NO_REPLY"`). OpenRouter seats in `snapshot` mode keep **no** notes (`"scratchpad": "none (no tokenizer)"` in `relay/setup.json`, omitting any notes prose/header and stripping `"notes"` from any shared wire schema); runs without `--response-schema` (or whose schema has no `"notes"` property) likewise keep no notes (`"scratchpad": "none (no response schema)"` / `"none (schema has no notes field)"`), and asking for `--scratchpad` or `"scratchpad": true` on an OpenRouter seat or without a `"notes"` schema is refused (`exit 1`). Mixing note-keeping and no-notes automated seats at one table is refused unless explicitly marked via `"mixed_scratchpad_arm": true` in `seats.json` or `--mixed-scratchpad-arm`.
- **`emc` (playtest toggle):** keeps the most recent `5` completed `(user, assistant)` pairs verbatim and compacts older turns into `<game-dir>/relay/seats/<Guild>.emc.md` (first `160` characters of each earlier reply under `=== YOUR EARLIER REPLIES (the first 160 characters of each, from turns before the last 5) ===`) ahead of the current turn prompt.
- **`full`:** replays the `"system"` wrapper followed by every stored `user` and `assistant` turn in order and the new `to-seat` block. Even if `--wrapper` is still passed on later turns, the `"system"` wrapper is recorded once on turn 1 and never duplicated.

```sh
OPENROUTER_API_KEY=... cargo run -p league-relay -- turn \
  --game-dir /path/to/game-03 \
  --day 01 \
  --round talk \
  --seats /path/to/game-03/seats.json \
  --wrapper /path/to/wrapper.md \
  --live \
  --cap-credits 2.50
```

### Later turns

Once `<game-dir>/relay/seats/<Guild>.jsonl` holds turn 1, `--wrapper` can be omitted on later turns; `league-relay` reuses the stored `"system"` entry and applies the game's recorded `memory_mode` (`snapshot` by default):

```sh
OPENROUTER_API_KEY=... cargo run -p league-relay -- turn \
  --game-dir /path/to/game-03 \
  --day 01 \
  --round act \
  --seats /path/to/game-03/seats.json \
  --live \
  --cap-credits 2.50
```

### Structured output (`--response-schema`), negotiation baseline/messages, and wording table

#### Structured Output (`--response-schema`)

Passing `--response-schema <path>` attaches `response_format: {"type": "json_schema", "json_schema": {"name": ..., "strict": ..., "schema": ...}}` per vLLM's `/v1/chat/completions` structured-outputs specification (defaulting bare schema objects to pinned name `"seat_turn_response"`).

- **Identifier & character rules:**
  - Requires ASCII `[A-Za-z0-9_-]+` property names everywhere.
  - Refuses any Unicode 18.0.0 `Default_Ignorable_Code_Point` via ICU4X `icu_properties` `2.4.0` compiled data — including tag characters `U+E0000`–`U+E007F`, Variation Selectors `U+FE00`–`U+FE0F` and Supplement `U+E0100`–`U+E01EF`, `U+1BCA0`–`U+1BCA3`, `U+180B`–`U+180F`, and zero-width/bidi format code points — across all schema strings, `--wrapper`, and `chat_template_kwargs` (`P39-B3`).
  - Applies Unicode 18.0.0 UAX #15 NFKC/NFKD (`icu_normalizer` `2.4.0`) plus a Latin fold table (including small-caps `ᴀ`–`ᴢ`, IPA/Latin-Extended variants, cross-script look-alikes such as `ו`->`i`, `ь`->`b`, `п`->`n`, and second-pass ASCII leet `0->o, 1->i, 3->e, 4->a, 5->s, 7->t, 8->b`) across every model-visible schema and operator string.
- **Note / Scratchpad naming bans (operator & schema strings):**
  - Refuses `"scratch"` followed by `"pad"` across any non-letter separator including whitespace (`"scratchpad"`, `"scratch pad"`, `"scratch-pad"`, `"scratch,pad"`, `"s c r a t c h p a d"`), keeping cross-word over-refusals such as `"scratch paddle"` and `"from scratch, padding the offer"`. Fails at setup with `error: invalid arguments: response_format '<path>' cannot contain legacy or confusable 'scratchpad' text; use 'notes'`.
  - Splits raw text **only** on the 11 visible or line-break whitespace characters (`U+0020`, `\t`, `\n`, `VT` `U+000B`, `FF` `U+000C`, `\r`, `NEL` `U+0085`, NBSP `U+00A0`, `LINE SEPARATOR` `U+2028`, `PARAGRAPH SEPARATOR` `U+2029`, and ideographic space `U+3000`) **before** NFKC normalization (stripping `U+1680`, `U+2000`–`U+200A`, `U+202F`, `U+205F` and digits on the non-leet pass inside tokens), skips empty/punctuation-only/digit-only tokens, rejoins consecutive single-letter folded tokens both mid-input and at end-of-input, and refuses any model-visible identifier (root **and** nested) or prose (`description`, `enum`, `const`, `title`, `examples`, `default`, `$comment`, schema `name`, `--wrapper`, and `chat_template_kwargs` keys/strings) when any token or rejoined single-letter run contains `"note"` — with the sole exemption being the pinned top-level `properties.notes` field and its pinned instruction (use names without `"note"` such as `credit_slips`). Fails before any HTTP or `/tokenize` call with `error: [INVALID_USAGE] invalid arguments: response_format '<path>' cannot mention 'notes' or a confusable variant outside top-level 'properties.notes'`.
  - **Refused `"note"` shapes:** standalone `note`/`notes`, compounds (`notepad`, `keynote`, `notebook`, `noted`, `denote`, `footnote`, `credit_notes`, `note_to_self`, `notesCount`, `noteTaking`), punctuation/digit/non-visible-space-split tokens (`no,tes`, `not.es`, `(no)(tes)`, `no-tes`, `no1tes`, `no\u{200A}tes`, `no\u{2009}tes`, `no\u{202F}tes`, `Do\u{200A}not\u{200A}exceed`, `not-exceed`, `no/tea`), and single-letter runs (`n o t e`, `n o t e s`, `"Write in n o t e s"`, `n - o - t - e`, `n 1 o 2 t 3 e`).
  - **Accepted shapes:** cross-word English across the 11 visible/line-break whitespace separators (`"Do not exceed"`, `"not enough"`, `"can not end"`, `"no tea"`, `"piano technique"`), non-`"note"` words (`monotone`, `another`, `nothing`, `knot`, `nominate`, `"into each"`, `"go to town"`), non-banned single-letter runs (`"I am"`, `"a b c"`, `"A to Z"`, `"1 2 3"`), CJK-separated `no中tes`, and multi-letter visible-whitespace splits such as `no tes` / `not es` (documented limit so `"Do not exceed"` never false-positives).
- **Schema structural constraints:**
  - Enforces an exact top-level allow-list of `type`, `properties`, `required`, and boolean `additionalProperties` whenever the schema carries `"notes"`.
  - Refuses `$dynamicRef`, `$recursiveRef`, `$anchor`, `$dynamicAnchor`, and `$recursiveAnchor` everywhere at any depth; refuses `$ref` anywhere in a note-keeping schema (inline sub-objects instead of top-level `$defs`/`$schema`; schemas without top-level `"notes"` may use `$defs` + `$ref` for non-`"note"` sub-objects).
  - Refuses duplicate or undefined `required` / `dependentRequired` entries; validates root and nested `propertyNames` and `patternProperties` against literal, character-class, and wildcard patterns targeting `note`, `notes`, or `scratchpad` (use closed `properties` with `additionalProperties: false` and no `patternProperties` when fixed keys are desired).
  - Refuses any keyword on `properties.notes` other than `type: "string"` and omitted/`null`/pinned `description` (forbidding `maxLength` so `MAX_SCRATCHPAD_TOKENS` is the sole limit), adds `"notes"` to `schema.required` when notes are kept, and strips `"notes"` from `properties` and `required` on seats that keep no notes.
- **Provenance & fallback:** Every non-pinned operator string configured at setup reaching a model is recorded in `<game-dir>/relay/setup.json` under `non_pinned_model_facing_strings` (numeric/boolean constraints are locked by `response_schema_sha256` and per-seat `reasoning` pins; per-turn text lives in `to-seat/` and transcripts). If a returned reply is invalid JSON or violates top-level type, `required` (including missing `"notes"`), `enum`, or `additionalProperties: false`, `league-relay` logs `outcome: "harness"` and falls back to the same single `"harness"` retry before `NO_REPLY`.

#### Inter-Seat Messages, No-New-Deals Baseline & Escaping

When `<game-dir>/to-seat/day-DD-<round>-<Guild>.negotiation.json` is present (`{"batna": "...", "whispers": [{"from_guild": "...", "intent_header": ..., "body": "..."}]}`):

- Requires a non-empty `batna` baseline and requires every `from_guild` to match another seated guild in `seats.json` (refusing spoofed sender names and self-sender messages matching the receiving seat).
- Composes `=== IF YOU MAKE NO NEW DEALS THIS TURN ===` (`no_new_deals`) and — only when `whispers` is non-empty — `=== MESSAGES FROM OTHER SEATS ===` (`other_seats_messages`) as active ordered sections.
- Caps `intent_header` + `body` together at `<= 120` words and `<= 1800` serialized characters (charging `body`'s quote characters, empty strings/containers, punctuation, escapes, and nesting depth `<= 8`), JSON-escapes quotes, control characters, Unicode bidi/line-separator controls, and ASCII/full-width `<`/`>` (`\u003c`/`\u003e`, `\uff1c`/`\uff1e`), and visibly `\uXXXX`-escapes (with RFC 8259 UTF-16 surrogate pairs for supplementary code points such as `U+E0000`–`U+E007F`) every Unicode 18.0.0 `Default_Ignorable_Code_Point` across whispers, `batna`, `to-seat/*.md`, saved `notes`, and `emc` excerpts without blocking a turn.
- **Enforcement boundary:** The `"scratchpad"` and `"note"`/`"notes"` refusals apply to **operator-supplied and pinned setup text** (`--wrapper`, `--response-schema`, and `chat_template_kwargs`), not plain-text words written by a seat (visible plain-text `"scratchpad"` or `"notes"` in whispers, `batna`, `to-seat/*.md`, saved `notes`, or `emc`/`full` replays passes through unchanged).

#### Model-Facing Wording Table & Preview Arms

- **Neutral arm (`--preview-tool off`, default):** Every label, header, JSON field name, `"notes"` schema key/description, default schema ID, and user-message section ordering lives in `MODEL_FACING_WORDING` (`crates/league-relay/src/wording.rs`) under `ACTIVE_WORDING_ARM` (`"v2_neutral_2026_11_15_r6"`), sealed in Row 5 of `ARM_RENDER_PATH_HISTORY` (`0x41e0641516f522895b4d322557758ae0`) across all `24` base render paths. Sends zero `tools`, performs no startup store probe, writes zero raw/tool-round/discarded-round sidecars when `eval_mode == false`, and omits `http_reply_sha256` from `relay/calls.jsonl`.
- **Preview arm (`--preview-tool on`):** Locks `PREVIEW_WORDING_ARM` (`"v2_preview_2026_11_20_r2"`, sealed in Row 7 `0xab5f158925fc9edd3ea7cb768f46038b` across `29` paths; historical Row 6 `v2_preview_2026_11_17_r1` stays sealed unedited) in `relay/setup.json`. On `round == act`, attaches `preview_call_budget_sentence` and `preview_turn_orders` (`AiPreviewRequest`: `market_actions`, `bundle`, `additionalProperties: false`, zero `assumptions`/`seat`/`counterparty`), runs `league_core::preview_seat_bundle`, wraps results in `AiPreviewWireOutput`, caps calls at `3` (`MAX_PREVIEW_TOOL_CALLS_PER_TURN`; `CALL_LIMIT_REACHED` on a 4th request, `NO_REPLY` if repeated), and returns `MALFORMED_TOOL_CALL` (consuming `1` call without a `harness` retry) on malformed `tool_calls`. On `round == talk`, zero `tools` or call-budget prompt are attached.
- **Control arm (`--preview-tool control`):** Locks `v2_control_2026_11_22_r2` (sealed in Row 9 `0x8c24e38f15e72300348fc2b85fb5d346`; historical Row 8 `v2_control_2026_11_21_r1` preserved). On `round == act`, attaches `draft_turn_orders` (same own-orders input schema as `preview_turn_orders`), runs the same `preview_seat_bundle` check, discards the projection, and reports bundle structure errors, refused market actions, and ineligible checks (`status: "refused"`), or returns `"Draft recorded. The orders are allowed; nothing was simulated or submitted."` when clean (**preview vs legality check only**).
- **Preconditions & local `llama-server` handling:**
  - Pre-Card-7 `setup.json` files omitting `preview_tool` load as `"off"`; switching `--preview-tool` (or using a superseded `r1` `setup.json`) on an existing `--game-dir` fails with `INCOMPATIBLE_SETUP` (`exit 1`).
  - With `--preview-tool on` or `control` (or `eval_mode`), `league-relay` probes `<game-dir>/relay/seats/` at startup via `.tool-round-write-probe.tmp` (`TOOL_ROUND_STORE_WRITE_FAILED`, `exit 2` if unwritable).
  - With `--preview-tool on` or `control` and `--round act`, each automated seat requires `<game-dir>/to-seat/day-DD-act-<Guild>.preview-state.json` (`PublicPreviewState`, matching that seat's `0`-based index in `seats.json`; otherwise `PREVIEW_STATE_MISSING`, `PREVIEW_STATE_MALFORMED`, `PREVIEW_STATE_DAY_MISMATCH`, or `PREVIEW_STATE_SEAT_MISMATCH` at `exit 1`).
  - When `config.eval_mode == true`, `control` and `on` omit `tools` after all `3` calls are spent, and `BackendKind::Local` sends `"cache_prompt": false`. Because `llama-server` forbids combining `response_format`/`json_schema` with `tools` in one request, rounds carrying `tools` omit `response_format` on the wire while executing at most one `trigger: "schema_commit"` finalization round (`tools: None`, `response_format: Some(...)`, intermediate outcome `"SCHEMA_COMMIT"`, diagnostic `schema_commit_transition`) when `is_local_schema_commit_eligible` matches.
  - `--schema-profile <flat|discriminated>` (`flat` default): selects the `market_actions.items` schema profile for `preview_turn_orders` / `draft_turn_orders` and paired `response_format` (`flat` preserves `r2` / `r1` sealed wire bytes unchanged; `discriminated` opts into the `v0.5.2` `r3` per-`action_kind` `oneOf` schema with `10` variants in `talk` and `9` in `silent`, recording `tool_schema_sha256` in `relay/setup.json` when `--preview-tool` is `on` or `control`).
  - On `BackendKind::Local`, invalid JSON-object `tool_calls[].function.arguments` strings are echoed as `"{}"` on the wire (keeping raw arguments in `tool-round-<round_index>.json` and returning `MALFORMED_TOOL_CALL`), and `tool_call_id_format` (`"auto"` [default], `"9char_alnum"`, or `"verbatim"`) governs wire `tool_call_id` normalization (`local_tool_call_id_rewritten` verbose diagnostic + `SavedToolRoundCall::wire_id` when rewritten).
- **Raw reply gate & sidecar persistence (`keeps_raw_sidecars()`):**
  - Active when `--preview-tool on`, `--preview-tool control`, or `eval_mode` is set. At `mod raw_reply_gate`, every UTF-8 chat-completions HTTP response (HTTP 200 or non-200, on-time or late, non-JSON, provider error, or thinking-only reply) is atomically written to `<game-dir>/relay/seats/<Guild>.day-DD-<round>.http-reply-round-<round_index>-attempt-<attempt>.json` (credential-redacted only, preserving game values verbatim) before any JSON parsing or branching; failure aborts immediately (`TOOL_ROUND_STORE_WRITE_FAILED`, `exit 2`, `http_reply_sha256: null`, `reply_sha256: null`).
  - Under locked `ureq` `3.5.2`, `Body::read_to_string()` caps HTTP bodies at `10 MiB` (`10 * 1024 * 1024` bytes) and rejects invalid UTF-8 on non-`text/*` responses (`TransportError::Network`, logging `error: "transport: ..."`, `http_reply_sha256: null`, `reply_sha256: null`).
  - After the raw write succeeds, `league-relay` writes `tool-round-<round_index>.json` (on-time HTTP 200 `act` tool-call rounds without provider `error`) and `discarded-round-<round_index>-attempt-<attempt>.json` (on-time `/tokenize` failures, `"SCHEMA_COMMIT"` rounds, and discarded HTTP 200 choices with non-empty content, transcript-kept reasoning, or `tool_calls`). Sidecars are never replayed to any model.

### Offline mock runs and Colab pre-booking check

For dry runs and harness checks without a key or network socket, pass `--mock-dir <dir>` containing `responses.json`:

```sh
cargo run -p league-relay -- turn \
  --game-dir /path/to/mock-game \
  --day 01 \
  --round talk \
  --seats /path/to/mock-game/seats.json \
  --wrapper /path/to/wrapper.md \
  --mock-dir /path/to/mock-fixtures \
  --cap-credits 1.00
```

#### Pre-booking check (`P43-B3`, required before booking any Colab window)

Before any Colab GPU window is booked, run the self-contained one-command `prebook-check` subcommand against the **actual playtest files** (`seats.json`, `--wrapper`, and `--response-schema` when the table uses structured output — never a scratch `seats.json` copy):

```sh
env -u OPENROUTER_API_KEY -u OPENAI_API_KEY -u VLLM_API_KEY -u LOCAL_API_KEY \
  cargo run -p league-relay --locked -- prebook-check \
  --seats /path/to/playtest-seats.json \
  --wrapper /path/to/playtest-wrapper.md \
  --response-schema /path/to/playtest-schema.json
```

(Omit `--response-schema` for schema-less plain-text tables; pass `--memory-mode <snapshot|emc|full>` if the playtest uses `emc` or `full` rather than default `snapshot`.)

`league-relay prebook-check` refuses immediately if any API key (`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `VLLM_API_KEY`, `LOCAL_API_KEY`) is set in the environment, allocates a **fresh temporary `--game-dir` each run** (cleaned up automatically on exit so stale `relay/setup.json` state can never mask a change or collide), populates `to-seat/day-01-talk-<Guild>.md` for every seat in `seats.json`, writes a synthetic `mock/responses.json`, automatically supplies every private/ULA host from `local` `base_url` entries as `--allow-vm-host`, validates Act-round scratchpad rules and preview/control tool definitions plus `preview_call_budget_sentence` in memory when `--preview-tool on` or `--preview-tool control` is passed (`validate_prebook_act_preview_setup`, emitting `LogLevel::Verbose` `prebook_preview_tool_ok` without needing extra mock replies), runs one offline mock `turn` across all seats with zero network sockets and zero GPU calls, and checks **every model-visible string** across `--wrapper`, `--response-schema`, and every seat in `seats.json` (including each seat's `reasoning.chat_template_kwargs` and `reasoning.local_reasoning_budget_key`). It prints one `prebook-check: seat=<Guild> backend=<backend> outcome=<OK|FILE_MANUAL|FAILED> ...` line per seat (with `outcome=FAILED detail=<redacted SeatOutcome summary>` on any non-clean seat outcome) followed by `prebook-check: OK seats=<N> wording_arm=<arm> memory_mode=<mode> scratchpad="<status>" non_pinned_strings=<K>` and exits `0` when all seats succeed; if any seat fails, `prebook-check` returns `RelayError::PrebookCheckFailed` (`code: "PREBOOK_CHECK_FAILED"`, exit `2`), emitting text or `--error-format json` error output on `stderr` even when `-q`/`--silent` suppresses `stdout` summaries; any exit `1` or `2` must be fixed before booking the Colab window.

- **`responses.json` shape used by `MockDirTransport` and `prebook-check`:**
  ```json
  {
    "rules": [
      {
        "when_contains": "seat_turn_response_no_notes",
        "status": 200,
        "response": {
          "id": "mock-prebook-no-notes",
          "model": "mock-prebook",
          "choices": [
            {
              "message": {
                "role": "assistant",
                "content": "{\"orders\":[]}"
              }
            }
          ],
          "usage": {
            "prompt_tokens": 16,
            "completion_tokens": 8,
            "total_tokens": 24,
            "cost": 0.0
          }
        }
      },
      {
        "when_contains": "",
        "status": 200,
        "response": {
          "id": "mock-prebook-default",
          "model": "mock-prebook",
          "choices": [
            {
              "message": {
                "role": "assistant",
                "content": "{\"orders\":[],\"notes\":\"\"}"
              }
            }
          ],
          "usage": {
            "prompt_tokens": 16,
            "completion_tokens": 8,
            "total_tokens": 24,
            "cost": 0.0
          }
        }
      }
    ]
  }
  ```
  Rules are matched in order against the serialized request body via substring `when_contains` (`""` matches every request); `"notes": ""` keeps Turn 1 keyless with zero `/tokenize` calls on `local` note-keeping seats, `"cost": 0.0` satisfies `openrouter` cost accounting without charging credits, and omitting `--response-schema` uses a single `when_contains: ""` rule whose `content` is `"PREBOOK_MOCK_OK"`. (Any manual `turn --mock-dir` check must likewise create a fresh `--game-dir` per run.)
- **Seat fields required in `seats.json`:** top-level bare array `[...]` or object `{"seats": [...], "scratchpad": <optional bool>, "mixed_scratchpad_arm": <optional bool, true when seats mix scratchpad:true and scratchpad:false>}` where each entry in `seats` requires `"guild"` (case-insensitively unique `[A-Za-z][A-Za-z0-9_-]*`) and `"backend"`:
  - `"backend": "local"` — required: `"base_url"` (`http://127.0.0.1:<port>`, `http://[::1]:<port>`, `http://localhost:<port>`, or RFC1918/ULA `http://<ip>:<port>`), `"model"` (non-empty string), `"temperature"` (`0.0`–`2.0`), `"max_output_tokens"` (`>= 1`), `"timeout_secs"` (`> 0.0`), `"max_gpu_secs_per_call"` (`>= timeout_secs + 0.05`); optional: `"scratchpad"` (`true` default in `snapshot` mode with a note-keeping schema, or `false`), `"tool_call_id_format"` (`"auto"` [default], `"9char_alnum"`, or `"verbatim"`, forbidden on `"openrouter"` and `"file"`), and `"reasoning"` (`{"effort": "none"|"low"|"medium"|"high", "budget_tokens": <>= 1>, "local_reasoning_budget_key": "<ascii_ident>", "chat_template_kwargs": {...}, "exclude_from_transcript": <bool>}`, where `"exclude_from_transcript"` is required, at least one of `"effort"`, `"budget_tokens"`, or non-empty `"chat_template_kwargs"` must be set, `"effort"` when set on `local` is restricted to `"none"|"low"|"medium"|"high"`, optional `"local_reasoning_budget_key"` overrides the default wire field for `budget_tokens` when matching `[A-Za-z_][A-Za-z0-9_]*` without colliding with standard wire fields or containing `"scratchpad"`/`"note"` confusables, and every key/string in `chat_template_kwargs` is checked for `Default_Ignorable_Code_Point`, `"scratchpad"`, and `"note"` confusables).
  - `"backend": "openrouter"` — required: `"model"`, `"temperature"` (`0.0`–`2.0`), `"max_output_tokens"` (`>= 1`), `"timeout_secs"` (`> 0.0`), `"max_cost_per_call"` (`> 0.0` credits); optional: `"scratchpad"` (must be `false` or omitted in `snapshot` mode because OpenRouter exposes no `/tokenize`), and `"reasoning"` (requires `"exclude_from_transcript"` and at least one of `"effort"` `"none"|"minimal"|"low"|"medium"|"high"|"xhigh"|"max"`, `"budget_tokens"` `>= 1`, or non-empty `"chat_template_kwargs"`).
  - `"backend": "file"` — required: `"guild"`, `"backend": "file"`; optional: `"model"` (manual file seat; `--wrapper` and `--response-schema` are still validated by `prebook-check`).

## Directory layout and verbatim writes

Within `<game-dir>`:

- `to-seat/day-DD-<round>-<Guild>.md` — input block prepared for that seat and round (with optional `to-seat/day-DD-<round>-<Guild>.negotiation.json` carrying `batna` and untrusted `whispers`, and required `to-seat/day-DD-act-<Guild>.preview-state.json` holding `SeatObservation::to_public_preview_state()` JSON — where `seat` is that seat's `0`-based index in `seats.json` — when `--preview-tool on` or `--preview-tool control` runs on `round == act`).
- `from-seat/day-DD-<round>-<Guild>.md` — assistant reply written atomically (`*.tmp` + `flush` + `sync_all` -> rename) **byte-for-byte** (`reply.as_bytes()`, after stripping `<think>...</think>` when the seat's roster pins `exclude_from_transcript: true`) strictly **before** appending the `"OK"` line to `relay/calls.jsonl`. If `turn.lock` was compromised before writing, `from-seat/` is skipped and `calls.jsonl` records `"LEDGER_ERROR"` (`reply_sha256: null`); if writing `from-seat/` fails, `relay/calls.jsonl` records `"SEAT_OUTPUT_WRITE_FAILED"` (`reply_sha256: null`) instead of `"OK"`; if `turn.lock` is found compromised after writing `from-seat/`, the uncommitted `from-seat/` file is removed and `"LEDGER_ERROR"` (`reply_sha256: null`) is written to `relay/calls.jsonl` (`calls.pending.jsonl` is used only if that append fails); and if appending `"OK"` to `relay/calls.jsonl` fails after writing `from-seat/`, the uncommitted `from-seat/` file is removed and the pending entry written to `calls.pending.jsonl` is rewritten to `"LEDGER_ERROR"` with `reply_sha256: null` so subsequent retries are never blocked. Trailing newlines, line endings, and body bytes are neither added nor stripped — delivered `from-seat/` replies stay verbatim as received without redaction. Normally (on a completed delivery), the file's SHA-256 equals `reply_sha256` in `relay/calls.jsonl`; after a run interrupted between the `from-seat/` write and the `"OK"` line, the `from-seat/` file exists with only a `"RESERVED"` line (`reply_sha256: null`), the turn is missing from the transcript (`relay/seats/<Guild>.jsonl`), and the next run refuses that seat because the `from-seat/` file already exists.
- `relay/setup.json` — per-game configuration record (`memory_mode`, `cost_unit`, `wording_arm`, `preview_tool`, `scratchpad`, `mixed_scratchpad_arm`, optional `response_schema_name` and `response_schema_sha256`, `non_pinned_model_facing_strings`, and `seats` including per-seat `backend`, `scratchpad`, and `reasoning` pins), locked across turns (older `setup.json` files omitting `preview_tool` default to `"off"`; changing `--preview-tool`, using a pre-audit `setup.json`, or carrying a mismatched `wording_arm` refuses with `RelayError::IncompatibleSetup`, `C-17`).
- `relay/seats/<Guild>.jsonl` — leading `"system"` JSON line followed by `(user, assistant)` JSON line pairs for that seat (plus `relay/seats/<Guild>.scratchpad.md` in `snapshot` mode or `relay/seats/<Guild>.emc.md` in `emc` mode). Updated only when a turn delivers a non-empty valid reply.
- **Raw & structured sidecars (`relay/seats/<Guild>.day-<DD>-<round>.*`):**
  When `keeps_raw_sidecars()` is active (`--preview-tool on`, `--preview-tool control`, or `eval_mode`), three immutable sidecar file families may be written in `relay/seats/` (using a consistent `.retry-<k>.json` suffix on re-runs):
  1. `http-reply-round-<round_index>-attempt-<attempt>.json` (`SavedHttpReplyRecord`): written atomically at `mod raw_reply_gate` before any JSON parsing or branching (after a startup `.tool-round-write-probe.tmp` check; `TOOL_ROUND_STORE_WRITE_FAILED`, exit `2` on failure). Holds `day`, `round`, `guild`, `run_id`, `reservation_id`, `request_body_sha256`, `round_index` (`0`-based), `attempt`, `status`, `is_late`, `body_redacted`, `redacted_secret_field_paths`, `body_sha256`, and credential-redacted `body` (game values preserved verbatim; capped at `10 MiB` by `ureq` `3.5.2`).
  2. `tool-round-<round_index>.json` (`SavedToolRoundRecord`): written after parsing on-time HTTP `200` `act` responses without provider `error` that carry parsed `tool_calls` (including `TOOL_CALL`, repeat-limit `NO_REPLY`, and tool-call `COST_OVER_ESTIMATE` with `tool_result_sent: false`). Retains verbatim raw arguments, `calls[].id` verbatim, and optional `wire_id` when `tool_call_id_format` rewrites the wire ID.
  3. `discarded-round-<round_index>-attempt-<attempt>.json` (`SavedDiscardedReplyRecord`): written for on-time `/tokenize` failures, `"SCHEMA_COMMIT"` intermediate rounds (emitting `schema_commit_transition` diagnostics), and discarded HTTP `200` choice messages holding non-empty raw content, transcript-kept reasoning, or `tool_calls`.
  Sidecars are never replayed to any model; game folders contain sealed game values and must not be committed or published.
- **Call ledger (`relay/calls.jsonl`):**
  One JSON line per call or pre-call refusal with fields:
  - *Identity & request:* `time_utc`, `day`, `round`, `guild`, `attempt`, `trigger` (`"turn"`, `"tool_followup"`, `"schema_commit"`, or `"harness"`), `model_requested`, `model_returned`, `request_body_sha256`, optional `reservation_id`.
  - *Sidecar digests:* `http_reply_sha256` (omitted when `--preview-tool off` in Play mode; SHA-256 of the raw reply sidecar when `keeps_raw_sidecars()` is active, or `null` on timeout/transport failure/`PROMPT_PREP_ERROR`/`TOOL_ROUND_STORE_WRITE_FAILED`) and `reply_sha256` (delivered `from-seat/` SHA-256 on `"OK"`, `tool-round-*` SHA-256 on `"TOOL_CALL"` or repeat-limit `NO_REPLY`, `discarded-round-*` SHA-256 on `"SCHEMA_COMMIT"` / discarded non-empty HTTP 200 / `"TOKENIZE_UNAVAILABLE"`, else `null`).
  - *Tokens, timing & spend:* `prompt_tokens`, `completion_tokens`, optional `reasoning_tokens` (reported when `usage.completion_tokens_details.reasoning_tokens` or `usage.reasoning_tokens` is returned), `total_tokens`, `cost_unit` (`"credits"` or `"gpu_seconds"`), `cost` (OpenRouter credits or local `wall_secs` clamped to `max_gpu_secs_per_call`, or `null`), `charged_credits` (amount counted against `--cap-credits` or `--cap-gpu-secs`), optional `wall_secs`, `latency_ms`.
  - *Status:* `outcome` (`"OK"`, `"TOOL_CALL"`, `"SCHEMA_COMMIT"`, `"TOOL_ROUND_STORE_WRITE_FAILED"`, `"SEAT_OUTPUT_WRITE_FAILED"`, `"TOKENIZE_UNAVAILABLE"`, `"PROMPT_PREP_ERROR"`, `"harness"`, `"NO_REPLY"`, `"LATE_DISCARDED"`, `"RESERVED"`, `"CAP_REACHED"`, `"COST_UNKNOWN"`, `"COST_OVER_ESTIMATE"`, or `"LEDGER_ERROR"`) and optional redacted `error`.
- `relay/turn.lock` — per-game exclusive OS lock file held for the duration of `run_turn` (`pid` and `started_utc` while active, cleared and unlocked on exit) so two turns cannot run against the same `<game-dir>` concurrently.
- `relay/calls.reserved.jsonl` — active pre-call reservations (`outcome: "RESERVED"`, `charged_credits: max_cost_per_call`, tagged with a unique `reservation_id`) written atomically (`relay/calls.reserved.jsonl.tmp` + `sync_all` + rename under `relay/calls.side.lock`) before each transport call goes out and removed only after the call's final outcome has been `sync_all`-persisted to `relay/calls.jsonl` or `relay/calls.pending.jsonl`, so the normal path leaves only one line per call in `relay/calls.jsonl`; if a process dies between reserving and recording or exits `2` (`UNRECORDED_CHARGE`) when neither ledger nor side file can be written (detected when its `relay/calls.resv-<run_id>.lock` kernel lock is no longer held and no recorded entry carries its `reservation_id`), the reservation stays on disk and a later run reconciles the orphaned `RESERVED` line idempotently by `reservation_id` into `relay/calls.jsonl` at `max_cost_per_call` (do not enter an `UNRECORDED_CHARGE` into `relay/calls.jsonl` by hand, or it will be counted twice).
- `relay/calls.pending.jsonl` — durable side file written atomically under `relay/calls.side.lock` (full merged lines written to `relay/calls.pending.jsonl.tmp` with `create_new`, `flush`, and `sync_all`, then renamed over `relay/calls.pending.jsonl`) whenever appending a sent call's line to `relay/calls.jsonl` fails; included in the cap sum on the next run and migrated once into `relay/calls.jsonl` (then removed) as soon as `relay/calls.jsonl` is writable again.
- `relay/calls.side.lock` — short exclusive OS lock held only across side-file (`calls.pending.jsonl` and `calls.reserved.jsonl`) read-merge-rename and migration updates so concurrent writers never lose a line.

All automated seats (`local` or `openrouter`) in a turn run concurrently. An error, timeout, or missing input file on one seat never stops another seat from finishing.

### Exit codes, `--error-format`, and `--log-level`

Exit codes (`0` / `1` / `2` / `3` / `4`; `TurnLocked` carries its own distinct `4`, `#21`):

- **`0` (`EXIT_OK`):** clean completion (`--help`, passing `prebook-check`, or a `turn` where every seat succeeded or was `file`).
- **`1` (`EXIT_USER_ERROR`):** user or configuration refusal (invalid CLI flags or `LEAGUE_LOG_LEVEL`, forbidden secret placement, missing `--live` / `OPENROUTER_API_KEY`, invalid `--cap-*`, missing `--wrapper` on turn 1, invalid `seats.json`, `IncompatibleSetup`, or missing/malformed/wrong-day/wrong-seat `.preview-state.json` [`PREVIEW_STATE_MISSING` / `PREVIEW_STATE_MALFORMED` / `PREVIEW_STATE_DAY_MISMATCH` / `PREVIEW_STATE_SEAT_MISMATCH`] when `--preview-tool on` or `--preview-tool control` runs on `round == act`).
- **`2` (`EXIT_RUNTIME_ERROR`):** runtime failure — `UnrecordedCharge` (`code: "UNRECORDED_CHARGE"`, `retryable: false`), `ToolRoundStoreWriteFailed` (`code: "TOOL_ROUND_STORE_WRITE_FAILED"`, `retryable: false`), `PrebookCheckFailed` (`code: "PREBOOK_CHECK_FAILED"`, `retryable: false`, carrying redacted failed-seat summaries and emitting text or `--error-format json` errors to `stderr` even under `-q`/`--silent`), file/directory I/O or missing `--game-dir` (`code: "RELAY_IO"`), corrupt log/setup (`code: "CORRUPT_LOG"`), or a `turn` where `0` seats succeeded.
- **`3` (`EXIT_PARTIAL_SUCCESS`):** partial success — `turn` recorded cleanly on disk with `>= 1` clean seat (`Delivered` or `RelayedByHand`) and `>= 1` failed seat.
- **`4` (`EXIT_TURN_LOCKED`):** `TurnLocked` (`code: "TURN_LOCKED"`, `retryable: true`, `#21`) — a second concurrent `league-relay turn` holds `<game-dir>/relay/turn.lock`, or the lock was deleted/replaced mid-turn (detected by the post-lock file-identity check). Kept distinct from the generic runtime error `2` so automation can single out and retry a lock refusal without confusing it with an I/O failure or a zero-clean turn.
- **BREAKING (`B7`) migration note:** Previously, `UnrecordedCharge` returned `3`, `RelayError::{Io, CorruptLog}` returned `1`, and partial failure returned `2`, and `stderr` printed `error: <msg>` instead of `error: [CODE] <msg>; hint: <hint>`. `TurnLocked` again carries its own distinct exit `4` (`#21`) rather than sharing the generic runtime `2`. Automation checking exit `3` to detect unrecorded spend MUST check exit `2` together with `--error-format json` `code == "UNRECORDED_CHARGE"`, automation detecting a lock refusal should check exit `4` (`code == "TURN_LOCKED"`), and any parser reading `stderr` errors should pass `--error-format json`.

Structured error and verbosity controls:

- `--error-format <text|json>` (`text` default): encodes runtime and CLI errors on `stderr` either as `error: [CODE] <message>; hint: <hint>` (`text`) or as compact `{code, message, hint, cause?, retryable}` JSON (`json`).
- `--log-level <silent|normal|verbose|debug>` (aliases `-q`/`--silent`, `-v`/`--verbose`, `--debug`; or `LEAGUE_LOG_LEVEL`, default `normal`, CLI flags take precedence): `silent` suppresses normal `stdout` summaries; `verbose` logs `[verbose]` timings and cap accounting to `stderr`; `debug` adds `[debug]` redacted transport, SHA-256 hash, and `turn.lock` metadata (never prompt/reply/whisper/scratchpad bodies) and unlocks `stack backtrace:` on panics.

#### Exit Code & Operator Error Quick Reference

| Exit / Code | Meaning | Operator Action |
|---|---|---|
| Exit `0` (`EXIT_OK`) | Clean completion (`--help`, `prebook-check`, or `turn` where all seats succeeded or are `file`) | Proceed to next turn / round. |
| Exit `1` (`EXIT_USER_ERROR`) | Configuration or flag refusal (`INVALID_USAGE`, `INVALID_SEAT_CONFIG`, `INCOMPATIBLE_SETUP`, `MISSING_WRAPPER`, `LIVE_FLAG_REQUIRED`, `MISSING_API_KEY`, `PREVIEW_STATE_*`) | Fix CLI flags, `seats.json`, or `to-seat/*.preview-state.json`, or start a fresh `--game-dir` on `INCOMPATIBLE_SETUP`. |
| Exit `2` (`EXIT_RUNTIME_ERROR`) | Runtime failure or zero clean seats (`PREBOOK_CHECK_FAILED`, `TOOL_ROUND_STORE_WRITE_FAILED`, `UNRECORDED_CHARGE`, `RELAY_IO`, `CORRUPT_LOG`) | See specific code row below. |
| Exit `3` (`EXIT_PARTIAL_SUCCESS`) | Partial success: `>= 1` clean seat (`Delivered`/`RelayedByHand`) and `>= 1` failed seat | Inspect `relay/calls.jsonl` for the failed seat(s); proceed or retry per referee rules. |
| Exit `4` (`EXIT_TURN_LOCKED` / `TURN_LOCKED`) | Another `league-relay turn` holds `<game-dir>/relay/turn.lock`, or lock was deleted/replaced mid-turn | Wait for the active process to finish **without** deleting `relay/turn.lock`, then retry. |
| `PREBOOK_CHECK_FAILED` (exit `2`) | One or more seats failed `prebook-check` (`stderr` prints failing seat/schema detail) | Fix `seats.json`, `--wrapper`, or `--response-schema` and re-run `prebook-check` before booking GPU time. |
| `TOOL_ROUND_STORE_WRITE_FAILED` (exit `2`) | `<game-dir>/relay/seats/` unwritable at startup probe or sidecar write failed | Restore directory permissions / free disk space under `<game-dir>/relay/seats/` and re-run. |
| `UNRECORDED_CHARGE` (exit `2`) | Neither `relay/calls.jsonl` nor `relay/calls.pending.jsonl` could be written after a sent call | Restore write permissions under `<game-dir>/relay/`; **do not** copy the charge into `calls.jsonl` manually (next run reconciles `relay/calls.reserved.jsonl`). |
| `CAP_REACHED` / `COST_OVER_ESTIMATE` / `COST_UNKNOWN` | Budget cap hit, call exceeded `max_cost_per_call`/`max_gpu_secs_per_call`, or OpenRouter omitted `usage.cost` | Raise `--cap-*` or `max_*_per_call` on a fresh turn, or inspect provider usage payload. |
| `LEDGER_ERROR` | `relay/calls.jsonl` append failed and fell back to `relay/calls.pending.jsonl` | Restore write permissions on `relay/calls.jsonl`; next run migrates `calls.pending.jsonl` automatically. |

## Seat file format

The seat file is JSON (`{"seats": [...]}` or a bare `[...]` array), with one object per seated guild. A single `seats.json` cannot mix `"local"` and `"openrouter"` seats (either backend may share a table with `"file"` seats).

**Example 1 — Local VM server (`"backend": "local"`):**

```json
{
  "seats": [
    {
      "guild": "Saltworks",
      "backend": "local",
      "base_url": "http://127.0.0.1:8080",
      "model": "Mistral-Nemo-Instruct-2407",
      "temperature": 0.4,
      "max_output_tokens": 1024,
      "tool_round_max_output_tokens": 1024,
      "schema_commit_max_output_tokens": 2048,
      "timeout_secs": 120,
      "max_gpu_secs_per_call": 125,
      "tool_call_id_format": "9char_alnum",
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
    {
      "guild": "Smiths",
      "backend": "file",
      "model": "claude-sonnet-5-5"
    }
  ]
}
```

**Local Server Guidance (`vLLM` vs. `llama-server` `b12969 --jinja`):**

| Setting | vLLM (Play Mode default) | `llama-server` (`llama.cpp` `b12969 --jinja`) |
|---|---|---|
| `reasoning.local_reasoning_budget_key` | Defaults to `"thinking_token_budget"` when omitted in Play mode. | Set `"reasoning_budget_tokens"` explicitly in Play mode (selected automatically in Evaluation mode with `--serving-manifest`). |
| `tool_call_id_format` | `"auto"` (or `"verbatim"`). | `"auto"` normalizes Mistral-family models (`mistral`, `nemo`, etc.) to `[A-Za-z0-9]{9}`; set `"9char_alnum"` explicitly for `Mistral-Nemo-Instruct-2407` and custom Mistral-style Jinja templates (verified by startup `POST /apply-template` preflight) or `"verbatim"` to keep raw IDs. |
| `tool_round_max_output_tokens` / `schema_commit_max_output_tokens` | Optional positive integer overrides for tool-calling and `SCHEMA_COMMIT` rounds (`"local"` only). | Useful when `max_output_tokens` needs extra headroom on `SCHEMA_COMMIT` finalization without inflating intermediate tool rounds; defaults to `max_output_tokens` when omitted. |
| `--schema-profile <flat\|discriminated>` | `flat` (default `r2` schema, byte-identical to prior releases). | `discriminated` opts into `r3` per-`action_kind` `oneOf` `market_actions.items` validation compatible with `llama-server b12969` GBNF `json_schema_to_grammar`. |
| `reasoning.chat_template_kwargs` | Passed directly in request body (e.g. `{"enable_thinking": true}`). | Passed directly; requires `--jinja` on `llama-server`. |
| `reasoning.exclude_from_transcript` | `true` strips `<think>...</think>` before `from-seat/` and transcripts; `false` keeps them. | Must be `false` (or `reasoning` omitted) in Evaluation Mode. |

See [Stage 2 Local-Model Serving Profiles and Diagnostics Triage](../eval-harness.md#stage-2-local-model-serving-profiles-and-diagnostics-triage) for verified `llama-server b12969 --jinja` launch flags, per-model `seats.json` profiles (`Qwen2.5-7B-Instruct`, `Granite-3.3-8B-Instruct`, `Qwen2.5-14B-Instruct`, `Mistral-Nemo-Instruct-2407`), and `league-eval report` diagnostics.

**Example 2 — OpenRouter + manual `file` seats (`"backend": "openrouter"`):**

```json
{
  "seats": [
    {
      "guild": "Saltworks",
      "backend": "openrouter",
      "model": "google/gemini-2.5-pro-06-05",
      "temperature": 0.7,
      "max_output_tokens": 1024,
      "timeout_secs": 120,
      "max_cost_per_call": 0.05
    },
    {
      "guild": "Weavers",
      "backend": "openrouter",
      "model": "openai/gpt-oss-120b",
      "temperature": 0.7,
      "max_output_tokens": 1024,
      "timeout_secs": 120,
      "max_cost_per_call": 0.05
    },
    {
      "guild": "Smiths",
      "backend": "file",
      "model": "claude-sonnet-5-5"
    }
  ]
}
```

Validation rules:

- `guild`: case-insensitively unique across the seat file, matching `[A-Za-z][A-Za-z0-9_-]*`.
- `backend`: `"local"`, `"openrouter"`, or `"file"` (`"local"` and `"openrouter"` cannot be mixed in the same seat file or game directory). A `"file"` seat makes no call and prints `outcome=FILE_MANUAL`.
- `base_url` (required for `"local"`): `http://` or `https://` base URL on loopback (`127.0.0.0/8`, `[::1]`, `localhost`) or an explicitly permitted `--allow-vm-host <host>` RFC1918 / IPv6 ULA address referenced by at least one `local` seat, with no URL credentials.
- `model` (required for `"local"` and `"openrouter"`): exact pinned model identifier (`provider/model` slug without `:` routing suffixes for `"openrouter"`). Floating aliases (`auto`, `latest`, `*-latest`, `*:latest`) and credential-shaped strings are rejected.
- `temperature` (required for `"local"` and `"openrouter"`): finite number in `0.0..=2.0`.
- `max_output_tokens` (required for `"local"` and `"openrouter"`): positive integer sent as `max_tokens`.
- `tool_round_max_output_tokens` (optional for `"local"` only, rejected on `"openrouter"` and `"file"`): positive integer (`>= 1`, `0` rejected) overriding `max_output_tokens` on rounds that attach `tools` (`request_tools.is_some()`), leaving wire payloads byte-identical when omitted.
- `schema_commit_max_output_tokens` (optional for `"local"` only, rejected on `"openrouter"` and `"file"`): positive integer (`>= 1`, `0` rejected) overriding `max_output_tokens` on `trigger: "schema_commit"` finalization rounds, leaving wire payloads byte-identical when omitted.
- `timeout_secs` (required for `"local"` and `"openrouter"`): positive finite wall-clock limit per call attempt in seconds; on `"local"` seats, `timeout_secs + 0.05 <= max_gpu_secs_per_call` is required.
- `max_gpu_secs_per_call` (required for `"local"`): positive finite number in GPU-seconds (`>= timeout_secs + 0.05`) reserved against `--cap-gpu-secs` before each call; each sent local attempt records raw `wall_secs`, clamps `cost` and `charged_credits` to at most `max_gpu_secs_per_call` (while failing closed with `COST_OVER_ESTIMATE` if `wall_secs > max_gpu_secs_per_call`), and reconciles orphaned `RESERVED` entries at `max_gpu_secs_per_call`.
- `max_cost_per_call` (required for `"openrouter"`): positive finite number in credits reserved against `--cap-credits` before each call.
- `reasoning` (optional for `"local"` and `"openrouter"`): `{ "effort": ..., "budget_tokens": <u32>, "local_reasoning_budget_key": <string>, "chat_template_kwargs": { ... }, "exclude_from_transcript": <bool> }` (`exclude_from_transcript` is required whenever `reasoning` is present so transcript exclusion is explicitly pinned). Per vLLM's Reasoning Outputs specification (<https://docs.vllm.ai/en/stable/features/reasoning_outputs/>), `"local"` seats accept `"effort": "none|low|medium|high"` (rejecting OpenRouter-specific `"minimal|xhigh|max"`), `"budget_tokens"` (sent in Play mode as `thinking_token_budget` for vLLM, and in Evaluation Mode when pinned to `llama.cpp` `b11433` `llama-server` via `--serving-manifest` as `reasoning_budget_tokens` per `tools/server/server-common.cpp:1455-1456`), optional `"local_reasoning_budget_key"` (overriding the default `thinking_token_budget` / `reasoning_budget_tokens` wire key on that `"local"` seat when matching `[A-Za-z_][A-Za-z0-9_]*`, non-colliding with standard wire fields, and free of `"scratchpad"`/`"note"` confusables; rejected on `"openrouter"` and `"file"` seats), `"chat_template_kwargs"`, and `include_reasoning` (`!exclude_from_transcript`), whereas `"openrouter"` seats accept all seven effort levels under `reasoning: { effort, max_tokens, exclude }`.
- `tool_call_id_format` (optional for `"local"`, forbidden on `"openrouter"` and `"file"`): `"auto"` (default, normalizing to unique `[A-Za-z0-9]{9}` wire IDs when `model_requires_9char_alnum_tool_call_id(seat.model)` matches Mistral-family tokens), `"9char_alnum"` (always normalize echoed wire `tool_call_id`s to unique `[A-Za-z0-9]{9}` IDs), or `"verbatim"` (always preserve scrubbed upstream `tool_call_id`s verbatim on the wire).
- Keys or tokens inside the seat file are rejected.

## Delivery failures and retries

A delivery failure is any of:

- transport or TLS/connection error;
- non-200 HTTP status or provider error object;
- empty or whitespace-only reply content;
- no complete reply within the seat's `timeout_secs`.

On the first delivery failure, `league-relay` logs the failed call in `relay/calls.jsonl` with `outcome: "harness"` and sends **one** identical retry (`attempt: 2`, `trigger: "harness"`, byte-identical request body and `request_body_sha256`). If a reply arrives after `timeout_secs` has elapsed, it is discarded rather than delivered, recorded in `relay/calls.jsonl` with `outcome: "LATE_DISCARDED"` (including its `cost` and token counts), and counted against `--cap-credits` before the `harness` retry starts. If the second attempt also fails, `league-relay` logs `outcome: "NO_REPLY"` (or `"LATE_DISCARDED"` if the second attempt also arrived after `timeout_secs`), writes no `from-seat` file, and leaves `relay/seats/<Guild>.jsonl` unchanged.

A non-empty reply in the wrong game form is **not** retried. It is written verbatim to `from-seat/` so the referee rules on it under the turn protocol.

## Credit cap, reservation, and fail-closed rules

How each call is reserved and charged:

- **Single-lock cap check and pre-send durable reservation:** before every call (including a `harness` retry), `league-relay` takes one lock on the call ledger and `relay/calls.side.lock`, sums `charged_credits` across `<game-dir>/relay/calls.jsonl`, any unmigrated lines in `<game-dir>/relay/calls.pending.jsonl`, and any other run's active or orphaned reservations in `<game-dir>/relay/calls.reserved.jsonl` (plus any unrecorded in-memory charge from the current run), checks `charged + reserved_in_flight + max_cost_per_call <= cap`, and atomically writes a `RESERVED` entry (`charged_credits: max_cost_per_call`) to `relay/calls.reserved.jsonl` before the transport call goes out.
- **Recorded vs charged credits:** every sent attempt records `cost` as what OpenRouter reported and `charged_credits` as `cost` when a valid `usage.cost` is present, or that seat's `max_cost_per_call` when no valid cost was recorded (including a late HTTP 200 without `usage`, an on-time empty HTTP 200 without `usage`, a client timeout before a `harness` re-send, or an orphaned `RESERVED` entry reconciled after a crash); pre-call refusals record `charged_credits: 0.0`.
- **OpenRouter usage accounting:** per OpenRouter's usage-accounting documentation (<https://openrouter.ai/docs/use-cases/usage-accounting>, read 2026-11-15), usage including cost is returned automatically on every response (`usage: {include: true}` is deprecated and has no effect), and any sent call missing `usage.cost` is charged at `max_cost_per_call`.
- **In-flight reservation and crash reconciliation:** when a call is allowed to start, that seat's `max_cost_per_call` stays in `reserved_in_flight` and on disk in `relay/calls.reserved.jsonl` (with a unique `reservation_id` and a kernel-locked `relay/calls.resv-<run_id>.lock` handle) until the call finishes and its final line (carrying that `reservation_id`) has been flushed and `sync_all`-persisted to `relay/calls.jsonl` (or atomically synced and renamed to `relay/calls.pending.jsonl`), strictly before the transient reservation is removed so neither a process crash nor an OS power cut in that transition can drop both records, while normal runs still leave strictly one line per call in `relay/calls.jsonl`. If a run dies before recording — or exits `2` (`UNRECORDED_CHARGE`) because neither `relay/calls.jsonl` nor `relay/calls.pending.jsonl` could be written — the reservation stays in `relay/calls.reserved.jsonl` and the kernel releases `calls.resv-<run_id>.lock`; the next run's `CallLedger::open` checks exact `reservation_id` identity (dropping a dead reservation only when an entry in `relay/calls.jsonl` or `relay/calls.pending.jsonl` already carries its non-empty `reservation_id`, so a same-seat re-run never erases a crashed call's spend and a blocked `calls.reserved.jsonl` rewrite never re-migrates an already-recorded `RESERVED` line) and migrates any unrecorded orphan once into `relay/calls.jsonl` at `max_cost_per_call` when writable, while sweeping any unheld `calls.resv-*.lock` files. Because an `UNRECORDED_CHARGE` is already held as a durable reservation that the next run counts at `max_cost_per_call`, never enter an `UNRECORDED_CHARGE` into `relay/calls.jsonl` by hand or it will be counted twice.

Refusal and fail-closed outcomes:

- **Cap reached (`CAP_REACHED`):** if `charged + reserved_in_flight + max_cost_per_call` would pass `--cap-credits <n>`, the call is not sent, `outcome: "CAP_REACHED"` is appended to `relay/calls.jsonl`, and nothing is written to `from-seat/` or `relay/seats/<Guild>.jsonl`.
- **Ledger write failure (`LEDGER_ERROR`):** if appending to `relay/calls.jsonl` fails after a sent call, the call's charge stays held in memory against `--cap-credits`, no further calls start in that turn (fail closed), and `league-relay` immediately persists the held lines to `relay/calls.pending.jsonl` so an operator `Ctrl-C` or abort before the turn ends does not lose them. Every side-file write acquires a short exclusive OS lock on `relay/calls.side.lock` (so even a compromised old run and a replacement run cannot overwrite each other's side-file lines), merges any existing unmigrated `relay/calls.pending.jsonl` lines with the new held lines, writes the full result to `relay/calls.pending.jsonl.tmp` (`create_new`, `flush`, `sync_all`), and atomically renames it over `relay/calls.pending.jsonl` (leaving any existing `relay/calls.pending.jsonl` untouched on write or rename failure, and refusing to overwrite a read-only `relay/calls.pending.jsonl`). At the end of `run_turn`, `league-relay` tries once more to append every pending line to `relay/calls.jsonl` (removing `relay/calls.pending.jsonl` if `relay/calls.jsonl` has recovered). On the next run, `CallLedger::open` counts `relay/calls.pending.jsonl` toward `--cap-credits` and, once `relay/calls.jsonl` is writable again, moves those lines into `relay/calls.jsonl` once (idempotently, with no double count) and removes `relay/calls.pending.jsonl` (note: on Windows `fs::remove_file` also deletes a read-only `relay/calls.pending.jsonl` after migration, and if directory permissions block removal on any platform, 1-to-1 deduplication still prevents double counting). If neither `relay/calls.jsonl` nor `relay/calls.pending.jsonl` can be written, `league-relay` keeps the call's pre-send `max_cost_per_call` reservation on disk in `relay/calls.reserved.jsonl` (which the next run counts automatically at `max_cost_per_call`), prints the total held credits first followed by every held line — both earlier unmigrated side-file/reservation lines and the current run's lines (`seat`, `day`, `round`, `attempt`, `charged_credits`, with secrets redacted across up to `64 KiB`) — in its `UNRECORDED_CHARGE` error on `stderr`, and exits `2` (`UNRECORDED_CHARGE`) warning the operator to restore write access and **not** enter the charge into `relay/calls.jsonl` by hand (entering it by hand would count it twice once the kept reservation reconciles).
- **Cost over estimate (`COST_OVER_ESTIMATE`):** if a returned `usage.cost` exceeds that seat's `max_cost_per_call`, `league-relay` records the returned cost in `relay/calls.jsonl` with `outcome: "COST_OVER_ESTIMATE"` and refuses any further calls in that turn (fail closed). Seats already in flight are not stopped, so the cap can be passed by their actual cost minus their estimate; the worst case per turn is the sum over in-flight seats (for example, at cap `0.02`, two concurrent seats with `max_cost_per_call: 0.01` that both return `0.05` record `0.10` before the turn stops).
- **Unknown cost (`COST_UNKNOWN`):** if a delivered HTTP 200 completion (`outcome: "OK"`) carries no `usage.cost`, or if a non-HTTP-status-error response reports token counts (`prompt_tokens` or `total_tokens`) without `usage.cost`, `league-relay` logs `cost: null` with `charged_credits: max_cost_per_call` and refuses any further calls in that turn with `outcome: "COST_UNKNOWN"` (fail closed). An empty or late HTTP 200 that carries no `usage` block at all is charged at `max_cost_per_call` and may still use its single `harness` re-send if `--cap-credits` allows.

## Secrets

`OPENROUTER_API_KEY` is read from the environment only. Passing `--api-key` (or any key flag) on the command line or placing a key field in `seats.json` is rejected without echoing the value. `ApiKey`, `LiveGate`, and `UreqTransport` redact the key in `Debug` output; error, diagnostic, JSON, and log paths cap untrusted input (`4 KiB` default, `64 KiB` on `UNRECORDED_CHARGE` and panic/diag paths), scrub `FORBIDDEN_LOCAL_KEY_ENVS` values (including `8+`-character substrings), `Bearer ...` / `sk-or-` / `sk-proj-` / `sk-ant-` tokens, XRPL family seeds, and sealed/unrevealed game secrets across all four `--log-level` settings (`silent`, `normal`, `verbose`, `debug`), and only then truncate to the display limit. The `league-relay` binary installs `install_redacting_panic_hook_with_level` at startup so `panic at ...` lines on `stderr` apply the same redaction and emit a scrubbed `stack backtrace:` strictly when `--debug` (`LEAGUE_LOG_LEVEL=debug`) is active.
