---
title: Reference
description: Design documents, paper-test records, Testnet qualification receipts, and CLI references for league-tui, league-relay, league-steward, league-eval, and league-scorer.
sidebar:
  order: 8
---

## Design documents

| Document | What it holds |
| --- | --- |
| [`docs/design-v2.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/design-v2.md) | The current design: the economy, the turn engine, contracts and reputation, scoring, politics, shocks and the season, the two modes, and the seed pools |
| [`docs/game-mode-protocol.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/game-mode-protocol.md) | Normative Game Mode protocol: Steward `BatchV1_1` + `Clawback` clearing, `close_time` cutoffs, `MemoData` firewall, Ed25519 whispers + `IntentHeader`, reserve pool sizing, Two-Track policy, and remote `--join` |
| [`docs/vps-deployment.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/vps-deployment.md) | Production Linux VPS + Caddy 2 Auto-TLS deployment runbook: `provision-ubuntu.sh`, `league-steward.service`, `Caddyfile`, hourly online SQLite WAL backups, wipe recovery, and 3-wave cleanup |
| [`docs/club-mode-design.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/club-mode-design.md) | Offline Club Mode specification: host/seat `no_std` boundary, hot-seat Privacy Curtain, timed passes, What-If Sandbox, save/resume security, and `SHIP_GATE` closure |
| [`docs/eval-harness.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/eval-harness.md) | Evaluation Mode harness: `talk`/`silent` conditions, scripted baselines, `seed-block`, `report`, and serving-manifest verification |
| [`docs/decision-scorer.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/decision-scorer.md) | Arm-blind decision scorer (`league-scorer`), closed-grammar `talk_rules_v2`, freeze files, and mechanism reporting |
| [`docs/checkpoint-trust.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/checkpoint-trust.md) | Checkpoint format v2 causal verification (`verify-checkpoints`) and three-gate scorer trust boundaries |
| [`docs/design.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/design.md) | The first design, kept for its history. `design-v2.md` supersedes it |
| [`docs/standalone-xrpld.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/standalone-xrpld.md) | The stand-alone `xrpld` harness: the pinned image, its limits and its isolation checks |
| [`docs/paper-test.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/paper-test.md) | How the paper playtests were run |
| [`docs/paper-test/`](https://github.com/mcp-tool-shop-org/merchant-league/tree/main/docs/paper-test) | The playtests' setups, logs, scores and results |
| [`docs/receipts/`](https://github.com/mcp-tool-shop-org/merchant-league/tree/main/docs/receipts) | Live checks taken on the Testnet, including the Phase 4a qualification receipts (`phase4a-testnet-qualification-2026-11-30/`) |

The Testnet is wiped periodically (for example, the `2026-11-25` reset), which deletes every account and transaction on it. After a wipe, older receipts' transaction hashes stop resolving. What they recorded, and the test vectors in `crates/league-ledger/tests/vectors/`, stay the evidence.

## `league-tui`

The terminal host runs both offline hot-seat **Club Mode** seasons (zero network calls) and remote HTTPS (or loopback HTTP) **Game Mode** seats (`--join`, prototype, source only).

```text
league-tui [options]
league-tui --join <URL> --seat <0..=5> [--save-dir <DIR>] [--preset <season|live-club>] [--allow-loopback-http] [--export-transcript[=<FILE>]] [options]
```

| Option | Meaning |
| --- | --- |
| `--save-dir <DIR>` | Directory for Club Mode saves (`club-<id>.save.json`, `.seal`, `.replay.json`) or remote `--join` `.league/` Ed25519 keystore and resume state (defaults to `.`; on Windows, place inside a user-owned folder) |
| `--resume <PATH>` | Resume from a `club-<id>.save.json` file or directory containing one (in-season resumes always open behind a Curtain; post-season resumes open on the public Session Standby reveal view or Completed End-of-Season tabs) |
| `--join <URL>` | Join a remote HTTPS (or plain loopback HTTP `127.0.0.1` / `[::1]`; `http://localhost` requires `--allow-loopback-http`) Game Mode Steward table as a human seat (`SEAT_HUMAN`) with Ed25519 read auth, Diplomatic Desk, and `[Verified on XRPL Ledger #...]` drawer |
| `--allow-loopback-http` | Permit `http://localhost` in addition to literal `127.0.0.1` / `[::1]` for local Game Mode testing |
| `--seat <0..=5>` | Seat index to claim (required with `--join` or `--script`, or for whisper relay integration) |
| `--preset <season\|live-club>` | Turn-pace preset for remote `--join` (`season` = 12h turns, `live-club` = 10m turns) |
| `--export-transcript[=<FILE>]` | Opt-in PII-scrubbed transcript export at season close (off by default) |
| `--whisper-relay <URL>` | Loopback off-ledger whisper relay URL (optional standalone wiring) |
| `--table-id <N>` | Explicit table ID (`>= 1`, for `--script` runs or local whisper/proof wiring) |
| `--ledger-proof <FILE>` | Local verified ledger proof metadata file for drawer display |
| `--script <FILE>` | Run non-interactive scripted turn harness from a JSON file |
| `--frames-out <FILE>` | Write rendered frames JSON/text output (requires `--script`) |
| `--turn-clock <180..=300>` | Override whole-turn clock budget in seconds (`75%` Sub-Pass A / `25%` Sub-Pass B across `H` humans; `210` default) |
| `--untimed` | Disable timed turn auto-locks (overrides Lobby and `.seal` clock settings; conflicts with `--turn-clock`) |
| `--pins` | Enable 4-digit table-local Curtain PINs entered interactively behind the Curtain (passing `--pin` on CLI fails with `PIN_CLI_FORBIDDEN`) |
| `--no-color` | Suppress all terminal palette colors across Lobby, Curtain, Turn, Standby, and End-of-Season screens (also honored automatically when the `NO_COLOR` environment variable is non-empty) |
| `--screen-reader` | Render a linear borderless plain-text turn view without box-drawing grids or multi-column splits (always color-free) |
| `--error-format <text\|json>` | Error output encoding on `stderr`: `text` (default `error: [CODE] ...; hint: ...`) or compact `StructuredError` JSON |
| `--log-level <level>` | Diagnostic verbosity: `silent`, `normal` (default), `verbose`, or `debug` (or `LEAGUE_LOG_LEVEL` env var) |
| `-q`, `--silent` | Shorthand for `--log-level silent` |
| `-v`, `--verbose` | Shorthand for `--log-level verbose` (turn/pass state transitions and resumed metadata after terminal restore) |
| `--debug` | Shorthand for `--log-level debug` (Curtain/drain events and scrubbed panic backtraces after terminal restore) |
| `--log-file <PATH>` | Mirror scrubbed diagnostic lines directly to `<PATH>` (`0600` permissions) |
| `-h`, `--help` | Print usage, CLI override precedence, and exit codes (succeeds without a TTY) |
| `-V`, `--version` | Print `league-tui` version (succeeds without a TTY) |

**CLI precedence:** `--turn-clock`, `--untimed`, `--pins`, `--no-color`, and `--screen-reader` override conflicting Lobby UI choices, resumed `.seal` settings, and `NO_COLOR`; `--log-level`, `-q`, `-v`, and `--debug` override `LEAGUE_LOG_LEVEL`.

### `league-tui` logging and panic safety

While the alternate screen is active, zero diagnostic lines are written to the terminal screen stream; buffered diagnostics flush to `stderr` only after cooked terminal mode is restored (`disable_raw_mode()` + `LeaveAlternateScreen`). Credentials, API keys, XRPL seeds, and sealed JSON keys are redacted across all four log levels, while PINs, private Vault notes, dealt mandates, staged orders, and commit salts are never passed to logger or panic lines. An uncaught panic restores cooked terminal mode before writing one redacted line to `stderr` (`stack backtrace:` appears solely under `--debug`).

### `league-tui` exit codes

| Code | Meaning |
| --- | --- |
| 0 | Clean completion (`--help`, `--version`, quit from Lobby or active/completed session cleanly) |
| 1 | User or configuration error (bad or conflicting flags, invalid `LEAGUE_LOG_LEVEL`, `--pin` on CLI [`PIN_CLI_FORBIDDEN`], missing `--resume` target [`INVALID_RESUME_TARGET`], conflicting or unreadable `--save-dir` target [`UNFINISHED_SEASON_EXISTS` / `SEASON_SAVE_EXISTS` / `SAVE_DIR_UNREADABLE`], or non-TTY launch [`TTY_REQUIRED`], checked before raw mode is entered) |
| 2 | Runtime error (corrupt `.save.json` / `.seal` checkpoint refusal, autosave failure [`TUI_AUTOSAVE_FAILED`], wedged pass error, or terminal I/O failure) |
| 3 | Partial success (season finalized cleanly through `TurnPhase::Completed`, but `club-<id>.replay.json` write, target check, or `.seal` wipe failed [`TUI_REPLAY_EXPORT_FAILED` / `REPLAY_TARGET_EXISTS`]; `.seal` stays intact for retry) |

An uncaught main-thread panic exits with Rust's standard code `101` after restoring cooked terminal mode.

## `league-relay`

The relay ran the paper playtests and automated Game/Eval AI seats: it sends one AI seat its turn, records the reply, validates whisper tick batches, and keeps a transcript per seat.

```text
league-relay turn --game-dir <dir> --day <DD> --round <talk|act> --seats <file> [options]
league-relay prebook-check --seats <file> --wrapper <path> [--response-schema <path>] [options]
league-relay whisper-tick --table-keys <file> --envelopes <file> --out-dir <dir> --table-id <id> --turn <N> --sub-round <K> [--state-file <file>] [--game-dir <dir> --day <DD> --batna-file <file>] [options]
league-relay [join] --join <table-url> --seat <0..=5> --save-dir <dir> [--preset <season|live-club>] [--allow-loopback-http] [--export-transcript[=<file>]] [--export-replay[=<file>]] [options]
```

- **`turn`** runs one round of one day for every seat in the seats file.
- **`prebook-check`** runs a whole turn offline in a fresh temporary folder using **built-in canned responses** (local/OpenRouter seats receive generated mock JSON matching `--response-schema` if set, while `file`-backed seats use a no-op manual transport; `--mock-dir` is not used here, and API keys must be unset). Passing runs print `prebook-check: seat=<Guild> backend=<...> outcome=OK|FILE_MANUAL ...` followed by `prebook-check: OK seats=<N> ...` and exit `0`.
- **`whisper-tick`** validates Ed25519-signed whispers for `--table-id` / `--turn` / `--sub-round` and emits a discrete tick-barrier release batch into `--out-dir` (`--game-dir`, `--day`, and `--batna-file` are optional and must be supplied together when auditing BATNA context).
- **`--join`** joins a remote HTTPS (or plain loopback HTTP `127.0.0.1` / `[::1]`; `http://localhost` requires `--allow-loopback-http`) Game Mode Steward table as a disclosed `SEAT_AI_SYNDICATE` seat using `.league/` Ed25519 keys under `--save-dir`, with Ed25519 signed reads, bounded transient RPC retry/backoff, SSRF-safe DNS pinning, opt-in scrubbed transcript export (`--export-transcript`, off by default), and opt-in verified replay export (`--export-replay[=<file>]`).

| Option | Meaning |
| --- | --- |
| `--game-dir <dir>` | Game directory containing `to-seat/` and `relay/` artifacts (required for `turn`; optional in `whisper-tick` when paired with `--day` and `--batna-file`) |
| `--day <DD>` | Two-digit market day identifier (required for `turn`; optional in `whisper-tick` when paired with `--game-dir` and `--batna-file`) |
| `--seats <file>` | Path to `seats.json` seat configuration (required for `turn` and `prebook-check`) |
| `--allow-loopback-http` | Permit `http://localhost` in addition to literal `127.0.0.1` / `[::1]` when using `--join` for local testing |
| `--wrapper <path>` | The system wrapper sent as the system message; required on a seat's first turn |
| `--memory-mode <mode>` | What a seat remembers: `snapshot` (the default), `emc` or `full` |
| `--response-schema <path>` | A JSON Schema the reply must follow |
| `--scratchpad` / `--no-scratchpad` | Keep, or drop, a seat's persistent notes |
| `--mixed-scratchpad-arm` | Allow a deliberate mix of seats with and without notes |
| `--live` | Allow live OpenRouter calls; needs `OPENROUTER_API_KEY` and `--cap-credits` |
| `--cap-credits <n>` | The total credit cap, checked against the call log before each call |
| `--cap-gpu-secs <n>` | The total GPU-seconds cap for local, OpenAI-compatible seats |
| `--allow-vm-host <host>` | One more local server address a local seat may use |
| `--mock-dir <dir>` | Run `turn` against canned responses in `<dir>/responses.json` (`prebook-check` generates its own built-in canned responses instead) |
| `--preview-tool <off\|control\|on>` | Select the act-round drafting or what-if preview tool (`off` default; `control` exposes `draft_turn_orders` with `control_fixed_reply`; `on` exposes own-orders `preview_turn_orders`). See [Preview-Tool Modes & Local Fallback](#preview-tool-modes--local-fallback) below. |
| `--schema-profile <flat\|discriminated>` | Select `market_actions.items` schema profile for tool and `SCHEMA_COMMIT` rounds (`flat` default in standalone `league-relay`; `league-eval` `v0.5.2` selects `discriminated` `r3` `oneOf` automatically). |
| `--communication <talk>` | Communication mode for Play runs (only `'talk'` is permitted; `'silent'` is reserved for `league-eval`) |
| `--state-file <file>` | Optional watermark state snapshot JSON (`whisper-tick`) |
| `--batna-file <file>` | BATNA context JSON when auditing with `--game-dir` and `--day` (`whisper-tick`) |
| `--error-format <text\|json>` | Error encoding on `stderr`: `text` (default) or compact `StructuredError` JSON |
| `--log-level <level>` | Diagnostic verbosity: `silent`, `normal` (default), `verbose`, or `debug` (or `LEAGUE_LOG_LEVEL`) |
| `-q`, `--silent` | Shorthand for `--log-level silent` |
| `-v`, `--verbose` | Shorthand for `--log-level verbose` (timings and cap accounting) |
| `--debug` | Shorthand for `--log-level debug` (redacted transport, hash, lock metadata, and panic backtraces) |
| `-h`, `--help` | Print the help |

#### Preview-Tool Modes & Local Fallback

- **Wording arms and tool exposure:** `off` (default) and `talk` rounds do not execute `tool_calls`. `control` locks wording arm `v2_control_2026_11_22_r2` and exposes `draft_turn_orders`, checking bundle structure, market eligibility, and refused actions while discarding projection/simulation outcomes and returning the fixed `control_fixed_reply` on clean pass. `on` locks wording arm `v2_preview_2026_11_20_r2` (while `v2_preview_2026_11_17_r1` stays sealed) and exposes own-orders `preview_turn_orders`. Odd `tool_calls` on `act` are refused via `MALFORMED_TOOL_CALL`.
- **Startup checks and artifact layout:** Both `control` and `on` probe `relay/seats/` writability at startup and require `to-seat/day-DD-act-<Guild>.preview-state.json` with `seat` equal to the `0`-based index in `seats.json`. Every chat-completions HTTP reply body is kept as received (`/tokenize` replies are not kept) in `relay/seats/<Guild>.day-DD-<round>.http-reply-round-<n>-attempt-<a>.json` linked by `http_reply_sha256`, credential-redacted only with game values kept as written by the model — including non-200, late, non-JSON, provider-error, and thinking-only / token-exhausted replies even though no answer was delivered. Credential-redacted (keeping game values as written) `tool-round-<n>.json` and `discarded-round-<n>-attempt-<a>.json` sidecars linked by `reply_sha256` are built from it without ever replaying raw or sidecar files to any model or showing them to seats. A game folder holds sealed game values in `relay/seats/` and `.seal`, so it must not be committed or published.
- **Orphan migration:** Raw files hold `body_sha256` and join by `reservation_id`: a fresh `"RESERVED"` line starts with `null`, and on the next run orphan migration scans regular `*.http-reply-round-*` files in that seat's `relay/seats/` directory and links the matching file's SHA-256 when `1` matches, keeps `null` when `0` match, or keeps `null` with one `[normal]` diagnostic naming `reservation_id` and match count when `>=2` match.
- **`BackendKind::Local` (`llama-server`, `v0.5.2`) rules:** `response_format` is omitted on the wire during tool-carrying rounds (and restored after `MAX_PREVIEW_TOOL_CALLS_PER_TURN = 3` in eval mode or on finalization). Stopping tools early with non-JSON or schema-invalid text — excluding `act` replies carrying non-empty `messages` (`ACT_REPLY_HAS_MESSAGES`) — logs an intermediate `SCHEMA_COMMIT` entry (`error: None`) and triggers one `trigger="schema_commit"` finalization round with `tools` omitted and `response_format` restored. Malformed or truncated non-object `tool_calls[].function.arguments` are preserved verbatim in `tool-round-<n>.json` (returning `MALFORMED_TOOL_CALL` in the tool response) while `"{}"` is echoed on the wire to prevent `llama.cpp` Jinja HTTP 500 errors.
- **Per-round output token budgets & `r3` schema profile (`v0.5.2`):** `Local` seats in `seats.json` accept optional positive integers `tool_round_max_output_tokens` and `schema_commit_max_output_tokens` (default `None`; rejected if `0` or set on non-`local` seats) to bound intermediate tool rounds and `schema_commit` finalization independently of `max_output_tokens`. Standalone `league-relay` keeps `--schema-profile flat` by default (`r1`/`r2` sealed immutability intact), whereas `league-eval` `v0.5.2` automatically selects `--schema-profile discriminated` (`r3` `oneOf`: `10` `action_kind` variants in `talk`, `9` in `silent`).

#### `llama-server --jinja` Local Model Compatibility Matrix

| Model | `tool_call_id_format` | Primary Failure Mode & Guidance |
| --- | --- | --- |
| `Qwen2.5-7B-Instruct` | `"auto"` (`verbatim`) | Flat schemas cause high incomplete-stub `act_inv` rates and `n_finish_reason_length` truncation. Use `discriminated` (`r3` `oneOf`) schemas via `league-eval` `v0.5.2` and keep `max_output_tokens` sufficient for full JSON replies. |
| `Granite-3.3-8B-Instruct` | `"auto"` (`verbatim`) | Prone to incomplete `market_actions` stubs under flat schemas, especially in `silent` mode. Use `discriminated` (`r3` `oneOf`) schemas and watch `nr_schema` and `act_inv` counters. |
| `Qwen2.5-14B-Instruct` | `"auto"` (`verbatim`) | Intermediate tool rounds can exhaust full `2048`-token budgets on prose before `SCHEMA_COMMIT`. Set `tool_round_max_output_tokens` and `schema_commit_max_output_tokens` in `seats.json` to cap round latency. |
| `Mistral-Nemo-Instruct-2407` | `"9char_alnum"` | Mistral Jinja templates reject non-9-character tool call IDs (`HTTP 400` / `PROMPT_TEMPLATE_FAILED`). Set `"tool_call_id_format": "9char_alnum"` in `seats.json` to normalize wire IDs to `[A-Za-z0-9]{9}`. |

**Configuration notes (`seats.json` & preflight):**

- Set `tool_round_max_output_tokens` lower than `max_output_tokens` on verbose models so tool-calling turns return JSON calls quickly without delaying `SCHEMA_COMMIT`.
- If `league-eval` startup `POST /apply-template` preflight fails on a Mistral-family model, follow the `stderr` hint and pin `"tool_call_id_format": "9char_alnum"` in `seats.json`.

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Done; every seat's turn was clean (`--help` and passing `prebook-check` also exit `0`) |
| 1 | User or configuration error (bad arguments or `LEAGUE_LOG_LEVEL`, bad seats file, refused key placement, live/local gate refusal, missing `--wrapper` on turn 1, incompatible setup, or missing/malformed/wrong-day/wrong-seat `.preview-state.json` [`PREVIEW_STATE_*`] with `--preview-tool control` or `on` on `act`) |
| 2 | Runtime error (`UNRECORDED_CHARGE`, `TOOL_ROUND_STORE_WRITE_FAILED`, file I/O or missing `--game-dir`, corrupt log/setup, failed `prebook-check`, or a `turn` with `0` clean seats) |
| 3 | Partial success (`turn` recorded cleanly on disk with at least `1` clean seat and at least `1` failed seat) |
| 4 | Retryable lock contention (`TURN_LOCKED`: a concurrent `league-relay turn` holds `relay/turn.lock`, or the lock was deleted/replaced mid-turn; retryable) |

An uncaught panic on the main thread exits with Rust's standard code `101` (with secrets redacted on `stderr`, and a stack backtrace emitted only under `--debug`).

**Breaking change (`B7`):** `UnrecordedCharge` and `RelayError::Io` / `CorruptLog` return `2`, `3` now means partial success, `TurnLocked` returns exit code `4` (`EXIT_TURN_LOCKED`, `retryable`) so automation can distinguish lock contention from runtime errors (`2`), and default `--error-format text` `stderr` output changed from `error: <msg>` to `error: [CODE] <msg>; hint: <hint>`. Scripts that matched exit `3` to catch unrecorded spend or scraped `error: <msg>` text must check exit `2` and pass `--error-format json` (`code == "UNRECORDED_CHARGE"`).

## `league-steward`

The production Game Mode Steward daemon hosts a table over loopback HTTP behind Caddy 2 Auto-TLS, backed by single-writer SQLite WAL and automatic 3-wave Phoenix wipe recovery (see [`docs/vps-deployment.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/vps-deployment.md)).

```text
league-steward serve [options]
league-steward preflight [--treasury-file <path>] [--prewarm-xrp <u64>]
league-steward status [--data-dir <path>]
league-steward reconcile [--data-dir <path>] [--keyring-file <path>] [--treasury-file <path>] [--backend <testnet|standalone>] [--rpc-url <url>] [--apply]
league-steward cleanup [--data-dir <path>] [--keyring-file <path>] [--treasury-file <path>] [--backend <testnet|standalone>] [--rpc-url <url>] [--dry-run] [--recycle-buffer-xrp <u64>]
league-steward healthcheck [--url <http://127.0.0.1:8470>] [--retries <u32>] [--retry-delay-ms <u64>] [--timeout-secs <u64>]
league-steward --help | -h
league-steward --version | -V
```

| Option (`serve`, CLI overrides `STEWARD_*` env) | Meaning |
| --- | --- |
| `--bind-host <addr>` | Loopback bind address only (`127.0.0.1`, `localhost`, or `::1`; `127.0.0.1` default, `STEWARD_BIND_HOST`; refuses non-loopback fail-closed) |
| `--port <u16>` | Loopback HTTP port (`0` allocates an ephemeral port; `8470` default, `STEWARD_PORT`) |
| `--backend <testnet\|standalone>` | Target XRPL backend (`testnet` default, `STEWARD_BACKEND`) |
| `--rpc-url <url>` | Loopback stand-alone `xrpld` HTTP URL (`standalone` backend only, `STEWARD_RPC_URL`) |
| `--table-id <u64>` | Table identifier `>= 1` (`1` default, `STEWARD_TABLE_ID`) |
| `--seats <4..=6>` | Total seat count (`4` default, `STEWARD_SEATS`) |
| `--human-seats <csv>` | Comma-separated human seat indices in `0..<seats>`; pass `""` for all-AI seats (`0,1` default, `STEWARD_HUMAN_SEATS`) |
| `--preset <season\|live-club>` | Turn-pace preset (`season` default, `STEWARD_PRESET`) |
| `--clock-scale <u32>` | Display clock scale `>= 1` (`1` default, `STEWARD_CLOCK_SCALE`) |
| `--layout-seed <u64>` | Chiral ring layout seed (`1` default, `STEWARD_LAYOUT_SEED`) |
| `--data-dir <path>` | Durable SQLite WAL + Archivist directory (`/var/lib/merchant-league` default, `STEWARD_DATA_DIR`) |
| `--keyring-file <path>` | Table XRPL keyring strictly outside `--data-dir` and git repos (`/etc/merchant-league/keyring.json` default, `STEWARD_KEYRING_FILE`) |
| `--treasury-file <path>` | Testnet Master Treasury seed strictly outside `--data-dir` and git repos (`/etc/merchant-league/treasury.json` default for `serve`/`cleanup`/`reconcile`, `STEWARD_TREASURY_FILE`) |
| `--auto-prewarm-xrp <u64>` | Minimum Master Treasury Testnet XRP on bootstrap (`400` default, `0` disables auto-faucet top-up, `STEWARD_AUTO_PREWARM_XRP`) |
| `--max-turns <u8>` | Optional clean exit once turn exceeds `N` (`STEWARD_MAX_TURNS`) |
| `--stop-file <path>` | Optional sentinel file triggering graceful drain and `PRAGMA wal_checkpoint(TRUNCATE)` (`STEWARD_STOP_FILE`) |

**`preflight` options:** Omitting `--treasury-file` and `STEWARD_TREASURY_FILE` on `league-steward preflight` skips treasury checks instead of defaulting to `/etc/merchant-league/treasury.json`. Passing `--prewarm-xrp <u64>` sets an optional Testnet faucet pre-warm target in XRP `>= 50` (and requires `--treasury-file` or `STEWARD_TREASURY_FILE`).

| Subcommand & Option | Default / Env | Meaning |
| --- | --- | --- |
| `status --data-dir <path>` | `/var/lib/merchant-league`, `STEWARD_DATA_DIR` | Durable directory containing `steward.sqlite3` for secret-free SQLite WAL inspection |
| `reconcile --data-dir <path>` | `/var/lib/merchant-league`, `STEWARD_DATA_DIR` | Durable directory containing `steward.sqlite3` and `archivist.json` |
| `reconcile --keyring-file <path>` | `/etc/merchant-league/keyring.json`, `STEWARD_KEYRING_FILE` | Table XRPL keyring JSON strictly outside `--data-dir` and git repos |
| `reconcile --treasury-file <path>` | `/etc/merchant-league/treasury.json`, `STEWARD_TREASURY_FILE` | Testnet Master Treasury JSON strictly outside `--data-dir` and git repos |
| `reconcile --backend <testnet\|standalone>` | `testnet`, `STEWARD_BACKEND` | Target XRPL backend (`standalone` requires `--rpc-url`) |
| `reconcile --rpc-url <url>` | none (`STEWARD_RPC_URL`) | Loopback HTTP `xrpld` URL (required with `standalone`, forbidden with `testnet`) |
| `reconcile --apply` | `false` (read-only audit) | Execute idempotent `ResubmitExistingBlob` and Step-5 `TurnCompleted` recovery (run only while `league-steward.service` is stopped) |
| `cleanup --data-dir / --keyring-file / --treasury-file / --backend / --rpc-url` | Same defaults as `reconcile` | Same path, containment, and XRPL backend options as `reconcile` |
| `cleanup --dry-run` | `false` | Print the 3-wave cleanup plan, skipped escrows, IOU clawbacks, and XRP sweeps as JSON with zero signed or submitted XRPL transactions |
| `cleanup --recycle-buffer-xrp <u64>` | `2` (`2 XRP`) | Liquid Testnet XRP buffer retained per recycled account (`0` `AccountDelete` calls) |
| `healthcheck --url <url>` | `http://127.0.0.1:${STEWARD_PORT:-8470}` | Plain loopback `http://127.0.0.1:<port>` or `http://localhost:<port>` target for `GET /v1/healthz` |
| `healthcheck --retries <u32>` | `1` (`240` in systemd unit) | Total probe attempts `>= 1`; `league-steward.service` sets `--retries 240` inside `TimeoutStartSec=300s` for slow Testnet bootstrap and Phoenix wipe recovery |
| `healthcheck --retry-delay-ms <u64>` | `500` (`1000` in systemd unit) | Delay between failed probe attempts in milliseconds |
| `healthcheck --timeout-secs <u64>` | `5` | Per-attempt HTTP request timeout in seconds (`>= 1`) |

### `league-steward` exit codes

| Code | Meaning |
| --- | --- |
| 0 | Clean completion (`--help`, `--version`, passing `preflight`/`status`/`reconcile`/`cleanup`/`healthcheck`, or graceful `serve` drain) |
| 1 | User or configuration error (bad flags/env, non-loopback `--bind-host`, or `--keyring-file`/`--treasury-file` inside `--data-dir` or a git repository) |
| 2 | Runtime error (ledger, `drand`, storage/reconciliation, or `healthcheck` failure; errors are secret-scrubbed) |

## `league-eval` and `league-scorer`

Evaluation Mode runs fixed-scaffold benchmarks and blind decision scoring (see [`docs/eval-harness.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/eval-harness.md) and [`docs/decision-scorer.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/decision-scorer.md)):

- **`league-eval`**: `play`, `branch`, `select` (with `--communication <talk|silent>` and scripted baselines `"ClubBot"`, `"random-legal"`, `"always-defect"`, `"tit-for-tat"`), `seed-block` (4-seat Latin-square rotational manifests and optional `--init-turn0` duplicate Turn-0 forks), `build-blind-inputs`, `verify-checkpoints` (format v2 causal replay), `freeze`, `join` (with descriptive mechanism reporting), and `report` (paired seed-level sign-flip p-values, studentized cluster bootstrap CIs, joined regret/sensitivity/mechanism summaries, optional `--seed-block <file>` coverage checks, and refusal/latency diagnostics).
- **`league-scorer`**: `candidates` and `score` (arm-blind deterministic rollout scorer; `--freeze` and `--verified-checkpoints` enforced).

### Report Refusals, `no_reply` & Latency Diagnostics

`league-eval report` surfaces per-arm `SCHEMA_COMMIT` recoveries (`schema_cmt` in `ARMS & VOIDED GAMES`), a `REFUSALS & NO_REPLY BREAKDOWN` table, per-item `market_actions[i]` parse refusals, and `LATENCY & TOKEN DIAGNOSTICS`.

| Column / Metric | Scope | Meaning & Triage |
| --- | --- | --- |
| `schema_cmt` | `ARMS & VOIDED GAMES` | Count of `SCHEMA_COMMIT` fallback recoveries (`n_schema_commit_recoveries`). High counts indicate models exhausting tool rounds or emitting prose before finalization. |
| `no_reply` | `REFUSALS & NO_REPLY BREAKDOWN` | Total rounds ending without a delivered reply (`nr_schema + nr_wrong_rnd + nr_transport`). Inspect the three `nr_*` columns to isolate schema vs transport failures. |
| `nr_schema` | `no_reply` subset | `no_reply` turns caused by `REPLY_SCHEMA_INVALID` or `parse_failure`. Indicates grammar/schema mismatch or truncated JSON. |
| `nr_wrong_rnd` | `no_reply` subset | `no_reply` turns carrying wrong-round payloads (e.g., late or failed `talk` replies with `bundle` orders). Check prompt round framing and `wrong_part`. |
| `nr_transport` | `no_reply` subset | `no_reply` turns from HTTP/transport errors, timeouts, or blank replies. Check `timeout_secs`, `tool_round_max_output_tokens`, and server health. |
| `act_inv` | All valid outcomes | `ACT_REPLY_INVALID` refusals across delivered `act` replies. Drop sharply under `v0.5.2` `discriminated` (`r3`) schemas and item isolation. |
| `talk_inv` | All valid outcomes | `TALK_REPLY_INVALID` refusals across delivered `talk` replies. Inspect `from-seat/` JSON structure and message limits. |
| `schema_inv` | All valid outcomes | Total `REPLY_SCHEMA_INVALID` refusals across all valid outcomes (broader than the `nr_schema` subset). |
| `wrong_part` | All valid outcomes | Combined `TALK_REPLY_HAS_ORDERS + ACT_REPLY_HAS_MESSAGES` wrong-round replies. Triggers preflight stop-line alerts above `5%`. |
| `msg_rcpt` | All valid outcomes | `MESSAGE_RECIPIENT_INVALID` diagnostics for invalid whisper targets. Only offending messages drop while valid sibling messages deliver. |
| `bundle_rej` | All valid outcomes | Valid outcomes whose whole `bundle` was rejected (`refused_bundles`). Inspect `RefusedBundleRecord` `error_code` and `bad_leg_index`. |

#### Per-Item `market_actions[i]` Isolation & `LATENCY & TOKEN DIAGNOSTICS`

- **Per-item parse-refusal telemetry (`parse_refused_market_actions`):** In `v0.5.2` `act` rounds, individual malformed `market_actions[i]` entries are isolated as `InvalidMarketActionDiagnostic` entries and counted in `parse_refused_market_actions` instead of wiping valid sibling actions or valid `bundle` orders. Top-level JSON/schema errors, invalid `bundle` fields, missing `market_actions`, wrong-round keys (`ACT_REPLY_HAS_MESSAGES`, `TALK_REPLY_HAS_ORDERS`), and `silent`-mode communication keys remain strict whole-reply refusals.
- **Per-trigger `LATENCY & TOKEN DIAGNOSTICS`:** `ReportArmSummary` and `report.txt` aggregate call counts, `wall_secs`, `prompt_tokens`, and `completion_tokens` broken down by request trigger (`turn`, `tool_followup`, and `schema_commit`), alongside `n_finish_reason_length` to spot token-cap truncation across local serving runs.

## Project files

- [CHANGELOG](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/CHANGELOG.md)
- [SECURITY.md](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/SECURITY.md)
- [LICENSE](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/LICENSE) (MIT)
