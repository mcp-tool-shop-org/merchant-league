<p align="center">
  <a href="README.md">English</a> | <a href="README.ja.md">日本語</a> | <a href="README.zh.md">中文</a> | <a href="README.es.md">Español</a> | <a href="README.fr.md">Français</a> | <a href="README.hi.md">हिन्दी</a> | <a href="README.it.md">Italiano</a> | <a href="README.pt-BR.md">Português (BR)</a>
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/mcp-tool-shop-org/brand/main/logos/merchant-league/readme.png" width="400" alt="Merchant League">
</p>

<p align="center">
  <a href="https://github.com/mcp-tool-shop-org/merchant-league/actions/workflows/ci.yml"><img src="https://github.com/mcp-tool-shop-org/merchant-league/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://codecov.io/gh/mcp-tool-shop-org/merchant-league"><img src="https://codecov.io/gh/mcp-tool-shop-org/merchant-league/graph/badge.svg" alt="Coverage"></a>
  <a href="https://scorecard.dev/viewer/?uri=github.com/mcp-tool-shop-org/merchant-league"><img src="https://api.scorecard.dev/projects/github.com/mcp-tool-shop-org/merchant-league/badge" alt="OpenSSF Scorecard"></a>
  <a href="https://www.bestpractices.dev/projects/17886"><img src="https://www.bestpractices.dev/projects/17886/badge" alt="OpenSSF Best Practices"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
  <a href="https://mcp-tool-shop-org.github.io/merchant-league/"><img src="https://img.shields.io/badge/landing-page-2ea44f.svg" alt="Landing Page"></a>
</p>

A slow-turn trading and politics game for four to six seats, played on the XRP Ledger **Testnet**. Seats can be people or AI players, at the same table and under the same rules.

**Status: prototype, under active design.** Offline **Club Mode** in `league-tui` is playable from source on one shared terminal (`4–6` human and `ClubBot` seats from Lobby through end-of-season scoreboard and replay export, with `NO_COLOR` glyphs and `--screen-reader`). Automated **Evaluation Mode** (`league-eval`, `league-scorer`, `league-relay`) runs `talk` and `--communication silent` arms, scripted baselines, 4-seat Latin-square `seed-block` manifests (with `--init-turn0` duplicate Turn-0 forks), blind checkpoint-verified decision scoring, and seed-clustered `report` inference (CI uses mock transports only, with no model calls). **Game Mode Phases 0–4** are built and qualified live against the public XRPL Testnet (`network_id = 1`, `rippled 3.5.0-rc6`): `league-steward` daemon binary (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`, `GET /v1/healthz`), multi-endpoint Testnet failover, `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, live multi-relay BLS12-381 `drand quicknet` consensus anchoring, hardened `hyper 1.12` server with Ed25519 read auth and SSRF-safe remote `--join`, single-writer SQLite WAL + ledger-anchored turn clocks + 5-step crash reconciliation, Archivist mirror + 3-wave Phoenix wipe recovery, Diplomatic Desk tab, verified-on-ledger drawer, opt-in scrubbed transcript export, and the `deploy/vps/` Linux VPS + Caddy 2 Auto-TLS + `systemd` + online WAL backup pack. Live VPS Playtest 1 deployment comes next. Tagged releases are source-only prototypes (`publish = false`), with no published binaries and no published container image. Testnet only: no real money, and no path to Mainnet.

## The game

- **A ring of merchants.** Each seat produces its own raw good and needs goods from the other seats to pay its upkeep, run its workshops and deliver to shared projects. Nobody can prosper alone, and no small group can either.
- **Simultaneous turns.** Every turn has three phases. Seats talk and trade in the open market; then each seat commits its orders in secret; then every seat's orders resolve at once, by the same rules for everyone.
- **Politics.** Councils set tariffs, cartels can open private markets, and charters rotate between seats through the season.
- **A season of 24 to 32 turns.** Shocks (a supply freeze, a tariff holiday, a demand surge or a spoilage spike) are forecast publicly a turn before they land, and the last turn is rolled, so nobody can plan a perfect final move.
- **Scoring.** A seat scores its net worth at the close, plus a hidden objective card dealt at the start. Every seat keeps a reason to play until the last turn.
- **Checked tables.** Every table is generated from a seed and checked before it is dealt. Each seat's starting value must sit within 3% of the table's average, and within 7% of the average when a seat is valued by what it adds to every group of seats.

The full design is in [`docs/design-v2.md`](docs/design-v2.md).

## Two ways to play

| Mode | Where it runs | Who it's for |
| --- | --- | --- |
| **Game mode** | the public XRPL Testnet, at about two turns a day | people, alone or with AI seats |
| **Training and evaluation mode** | a private stand-alone `xrpld` node in a local Docker container, closing ledgers in milliseconds | AI seats: training, benchmarks and replays |

Both modes share one rules engine. A game replays exactly from its seed and its log.

## What is built

| Crate | What it does |
| --- | --- |
| `league-core` | The rules engine: turn phases, contracts, scoring, season close, exact replay, offline BLS12-381 `drand quicknet` verification, state predicates, and isolated `ClubHost` / `EvalHost` session hosts |
| `league-error` | Shared `#![no_std]` structured error representation and credential/secret text scrubber |
| `league-seat-types` | `#![no_std]` seat-safe observations, preview DTOs, turn intents, and terminal screen view models |
| `league-seat-ui` | `#![no_std]` Club Mode and remote Game Mode lobby, composer, Diplomatic Desk, ledger drawer, accessibility (`NO_COLOR`, `--screen-reader`), reveal, and end-of-season renderers |
| `league-gen` | The table generator, with its fairness checks, commodity glossary, and seed pools |
| `league-ledger` | The XRPL Testnet client with multi-endpoint RPC failover and 8-amendment verification. It refuses any network that is not the Testnet (`network_id = 1`) |
| `league-standalone` | The stand-alone `xrpld` harness for training mode and Game Mode qualification, in a pinned, resource-capped container |
| `league-steward` | Production Game Mode Steward daemon (`league-steward` binary: `serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` clearing, `DelegateSet` Standing Regent, `MemoData` firewall, live `drand quicknet` consensus anchoring, hardened `hyper 1.12` + Ed25519 read-auth server (`/v1/healthz`), single-writer SQLite WAL + 5-step crash reconciler, Archivist mirror, 3-wave Phoenix rehydrator, and 3-wave reserve cleanup |
| `league-season` | The Testnet's announced reset dates, and wipe detection driving Phoenix recovery |
| `league-relay` | The automated AI-seat HTTP relay (`local` OpenAI-compatible and `openrouter`), Ed25519 whisper relay with typed `IntentHeader`s, SSRF-safe HTTPS/loopback `--join` remote AI seats (with `--export-replay`), strict token/scrubber filters, `eval_mode`, `--preview-tool <off\|control\|on>` arms, and `--schema-profile <flat\|discriminated>` |
| `league-eval` | The Evaluation Mode harness (`play`, `branch`, `select` across `talk` and `--communication silent` conditions, plus `"ClubBot"`, `"random-legal"`, `"always-defect"`, and `"tit-for-tat"` baselines), 4-seat Latin-square `seed-block` manifest generator (`--init-turn0`), pinned seat wrapper enforcement, `--serving-manifest` and local tool-template startup checks, and per-decision regret-input logging, plus `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, and seed-clustered `report` (`--seed-block`, refusal/`no_reply` breakdowns, and per-trigger latency/token diagnostics) |
| `league-scorer` | The arm-blind, deterministic decision scorer for Evaluation Mode (`candidates`, `score`); it does not depend on `league-eval` or `league-relay` |
| `league-tui` | The terminal client: offline Club Mode (Lobby, four-zone hot-seat turns, Privacy Curtain with optional PINs, timed passes, mid-turn save/resume, replay export) plus remote Game Mode (`--join`, Diplomatic Desk, verified-on-ledger drawer, `.league/` Ed25519 keystore, `SeasonMode`/`LiveClub` presets, opt-in scrubbed transcript export) |

## Play a season

Offline **Club Mode** runs a full `24..=32`-turn hot-seat season in your terminal (`4–6` human or `ClubBot` seats on one machine):

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

- **Lobby setup:** Choose seat count (`4–6`, `Left`/`Right`), toggle each seat between `Human` and `ClubBot` (`Space`), enter a clear `SeedPool::Dev` seed in `0..=9999` (reserved test seeds and other pools are refused by name), choose a turn budget (`180–300 s`, `210 s` default, or `Untimed` with `Space`), and toggle 4-digit table-local Curtain PINs. Press `Enter` on **Start Club Mode Table**. Starting while an unfinished `club-*.seal` exists in `--save-dir` is refused (`UNFINISHED_SEASON_EXISTS`); once exported, the next table receives the next free table ID without overwriting prior saves. Command-line flags (`--turn-clock`, `--untimed`, `--pins`) override conflicting Lobby and saved `.seal` choices (`league-tui --help` documents precedence; passing PIN digits via `--pin` on the CLI is refused).
- **Turn keys:** `1`/`2`/`3`/`Tab`/`BackTab` switch enabled composer tabs (`4: Diplomatic Desk (Disabled)` stays disabled); `F6` cycles focus across the Public Ledger, Composer Tabs, and Private Vault; `[`/`]` cycles action kinds or bundle sections; `Up`/`Down`/`PageUp`/`PageDown`/`Home` selects or scrolls; `Left`/`Right`/`+`/`-`/`Space` adjusts fields; `e` edits free-text overrides; `n` edits personal Private Vault notes; `Enter` submits an action, stages a bundle section, or runs the `p` What-If Sandbox; `Del`/`Backspace`/`X` clears staged orders; `c` toggles guild good names vs 3-letter codes (`[CRED]`, `[TMB]`); `d` expands or collapses the deterministic **Previously This Season** digest built from `PublicSweepReceipt`s; `r`/`F2` opens the Sweep Chronicle modal; `?`/`F1` opens the Keybindings & Phase Quick-Reference modal; `Ctrl+l`/`Ctrl+L` locks your pass and opens the Privacy Curtain; `q`/`Esc`/`Ctrl+c` quits cleanly.
- **Accessibility & resume clarity:** `league-tui` honours `NO_COLOR` (`https://no-color.org/`, non-empty env var) and `--no-color`, pairs genuinely color-coded states (market lock badges, Curtain readiness/PIN states, What-If `CRED`/debt/equity trajectories, resume digest `PBRS`/custody flags, refusal banners, and mandate awards) with `▲` / `▼` / `=` glyphs, offers `--screen-reader` for a linear borderless plain-text turn view (including Curtain, Standby, Lobby, and End-of-Season screens, preserving `EDIT DRAFT` / `EDIT NOTES` mode tags and tracking selection scroll), auto-expands the **Previously This Season** resume digest upon resuming multi-turn sessions (`[d]` toggles), and annotates `EndOfSeasonTab::Mandates` with deterministic turn-number provenance (`T<n>`).
- **Privacy Curtain, dead time & PINs:** Every hand-off, timeout, and in-season resume opens a public Privacy Curtain (clearing the alternate screen in place with `CSI 2 J` and never `CSI 3 J` scrollback purge), drains queued input, and enforces a `400 ms` input dead time both when opening and when lifting (lift dead time does not count against the arriving seat's clock). Press `Space` then `Enter` to lift; if PINs are enabled, type your masked 4-digit PIN (entered only behind the Curtain — the 1st turn sets it, later hand-offs verify it, wrong tries build zero seat observations, and 3 misses reset back to the unarmed Curtain).
- **Clock:** Timed turns split each budget `75%` Sub-Pass A / `25%` Sub-Pass B across all `H` human seats (`floor(0.75 * B / H)` s and `floor(0.25 * B / H)` s). Locking early advances immediately; idle Sub-Pass B timeouts resolve via the Standing Regent fallback doctrine.
- **Save & resume:** With `--save-dir <DIR>`, the host autosaves atomically at every Curtain, initial PIN commit, and Sweep leaving `TalkAndMarket`. Public state saves to `club-<id>.save.json`; hidden mandates, salts, pre-derived VRF proofs, notes, uncommitted bundles, and PINs stay solely in `club-<id>.seal`. Resume any time with `cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json` (or `--resume ./saves`, selecting the active `.seal` table): in-season resumes always land behind the active human seat's Curtain with a fresh pass clock (advancing any leading `ClubBot` cursors first), while post-season resumes land directly on the public `Session Standby` reveal screen (`AwaitingMandateReveal`) or `Completed` End-of-Season tabs so you can retry replay export. Passing `--resume` together with a different `--save-dir` is refused when that directory holds another `club-*.seal` file (`UNFINISHED_SEASON_EXISTS`, any table ID) or otherwise holds `club-<id>.save.json`, `.seal` or `.replay.json` for the same table ID (`SEASON_SAVE_EXISTS`, except when resuming a finished season whose own byte-identical regular `club-<id>.replay.json` is already in that directory with no conflicting `.save.json` or `.seal`, so an export retry after a failed source-`.seal` wipe proceeds); a directory holding only a finished, exported season with a different table ID is accepted without overwriting anything. Targeting a missing or empty `--save-dir` creates it if needed when exporting and still wipes the resumed `.seal` on successful export. An in-season resume into another `--save-dir` continues the season there and leaves the original directory's `club-<id>.save.json` and `.seal` in place. Exporting the replay in that same session wipes the original `.seal` too; if you instead quit and later resume from the new directory, the original `.seal` stays, still holding that season's private values and keeping the original directory's Lobby refusing a new season (`UNFINISHED_SEASON_EXISTS`). Delete that leftover copy only after you have quit and the season has saved in the new directory. Apart from that leftover, keep each season's `club-<id>.save.json`, `.seal` and `.replay.json` under the names and in the directory `league-tui` gave them; to move a season elsewhere, resume it with `--save-dir <EMPTY_DIR>` rather than renaming or moving the files by hand.
- **End of season & replay export:** After the Closing Bell closes `TalkAndMarket`, step through the public standby mandate-reveal stage (`Enter`/`Space` per seat, showing zero mandates beforehand) to finalize into the four-tab End-of-Season screen (`1: Scoreboard`, `2: Mandates`, `3: Metrics & Marks`, `4: Replay Export`). On Tab 4, press `e` or `Enter` to write and verify `club-<id>.replay.json` and wipe the private `.seal` file (if another season's replay already occupies that target path, export refuses `REPLAY_TARGET_EXISTS` without overwriting it; if export fails, `.seal` stays on disk so you can retry).

## Build from source

You need [Rust](https://rustup.rs/). The pinned toolchain (1.100.0) installs itself from `rust-toolchain.toml` on the first build.

```bash
git clone https://github.com/mcp-tool-shop-org/merchant-league.git
cd merchant-league
cargo test --workspace --locked
```

CI builds and tests on Linux, and the workspace is developed on Windows. Other platforms are untested.

Docker is needed for building and running the local Club Mode container image or running the stand-alone `xrpld` harness and Steward integration suites (live Docker tests are skipped unless you ask for them):

```bash
LEAGUE_XRPLD_LIVE=smoke cargo test -p league-standalone --test standalone_live --locked
LEAGUE_XRPLD_LIVE=full cargo test -p league-standalone -p league-steward --locked -- --test-threads=1
```

To verify public XRPL Testnet (`network_id = 1`) readiness and `drand quicknet` relays before hosting a Game Mode table behind Caddy 2 Auto-TLS (full runbook in [`docs/vps-deployment.md`](docs/vps-deployment.md)):

```bash
cargo run -p league-steward --bin league-steward --locked -- preflight
```

`bash scripts/verify.sh` runs the checks CI runs, except the stand-alone Docker harness and the Atlas map check. Coverage, `cargo audit`, the site build, and the held Club Mode container smoke gate run only when `cargo-llvm-cov`, `cargo-audit`, `npm`, and Linux `docker` (with POSIX `python3` `pty`/`fcntl`/`termios`) are available, and the script names any check it skipped.

## Run Club Mode in Docker (local build)

The Club Mode (`league-tui`) container image is **not yet published** to any container registry; the multi-stage `Dockerfile` is built locally and verified by the offline CI smoke gate (`scripts/smoke-container.sh`, no registry push).

```bash
docker build -t merchant-league:local .
mkdir -p saves
docker run --rm -it --network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves" merchant-league:local
```

On Windows with Docker Desktop, in PowerShell:

```powershell
docker build -t merchant-league:local .
mkdir saves
docker run --rm -it --network=none -v "${PWD}/saves:/saves" merchant-league:local
```

- **Saving & mounts:** On Linux Docker Engine, the default image user `65532:65532` cannot write to a host directory owned by your account (or `root`-created by a missing `-v` path), so pre-creating `./saves` and passing `--user "$(id -u):$(id -g)"` keeps saves owned by your non-root user without `chmod 777` or root. Alternatively, use a Docker named volume (`docker run --rm -it --network=none -v merchant-league-saves:/saves merchant-league:local`, without `--user`), which inherits the image's `65532:65532`-owned `/saves`. On Docker Desktop (macOS and Windows), bind-mount permissions are virtualized across the VM, so the PowerShell command above, and the same bind mount on macOS, work without `--user`, while WSL 2 Linux shells can run the Linux `--user` command above. With rootless Docker Engine, container user IDs map differently (inside the container your own files appear as `root`'s, and any other ID maps to a subordinate ID), so the `--user` command above does not give the container your own account; use the named volume there. Docker Desktop for Linux runs the engine in a VM and shares folders with it by its own mechanism; if the bind mount cannot save there, use the named volume too. Rootless Docker Engine, Docker Desktop for Linux and macOS were not tested by us.
- **Interactive terminal required:** Pass `-it` to play interactively. Launching without an attached TTY exits `1` with code `TTY_REQUIRED` and its `docker run --rm -it <image>` hint; `--help` and `--version` exit `0` without a TTY.
- **What the image holds:** Built from digest-pinned `rust:1.100.0-bookworm` (`@sha256:`) onto digest-pinned `gcr.io/distroless/cc-debian12:nonroot` (`@sha256:`), defaulting to non-root `65532:65532` in `WORKDIR /saves`. On top of that pinned distroless base (which carries no shell and no package manager), the build adds only `/usr/local/bin/league-tui`, `/usr/share/doc/merchant-league/LICENSE`, and an empty `/saves` directory owned by `65532:65532` — no toolchain, no source files, and zero network calls (`--network=none`).

## Security and data

- **What it touches.** In offline Club Mode (`league-tui`), `--save-dir` writes public `club-<id>.save.json`, private hot-seat `club-<id>.seal` (deleted upon successful replay export), verified `club-<id>.replay.json`, and optional `--log-file` metadata diagnostics (never logging PINs, Vault notes, mandates, staged orders, or commit salts, and redacting API/XRPL credentials and sealed JSON keys across all four log levels) on your own machine with zero network calls. In Game mode (`league-tui --join` / `league-relay --join`), a player's session keys stay on their own machine in the git-ignored `.league/` folder under `--save-dir` (on Windows, place `--save-dir` inside a user-owned folder because `.league/` inherits its parent folder's NTFS permissions), every seat-private `GET` and `POST` request is Ed25519-signed with `±60s` timestamp skew and replay-nonce checks, `--join` pins DNS and blocks non-loopback private/link-local SSRF addresses, and transcript export stays off unless explicitly requested. On a Game mode VPS host, `league-steward` binds loopback (`127.0.0.1` / `::1`) only behind Caddy 2 Auto-TLS, stores durable SQLite WAL + Archivist state in `--data-dir` (with zero seeds), refuses `--keyring-file` or `--treasury-file` inside `--data-dir` or any git repository (writing `0600` seed files strictly under `/etc/merchant-league/`), and isolates hourly `sqlite3 .backup` runs via `InaccessiblePaths=/etc/merchant-league`. The paper-test relay reads its OpenRouter key only from the `OPENROUTER_API_KEY` environment variable and makes no OpenRouter call without `--live` and a credit cap. Its local seats refuse any API key, reach only a loopback address or a VM address you allow with `--allow-vm-host`, and need a GPU-seconds cap. It keeps its transcripts in the game folder you give it.
- **What it does not touch.** No real money, no Mainnet, and nothing outside the folders above. There is **no telemetry**: nothing is sent anywhere except the calls a mode needs (the Testnet, a public randomness beacon and, for the relay, OpenRouter or the local model servers you allow).
- **Permissions.** Network access to the public XRPL Testnet and `drand quicknet` relays in Game mode (with Caddy 2 terminating public `:80`/`:443` on a VPS while `league-steward` stays loopback-only). Docker with `--network=none --user "$(id -u):$(id -g)" -v "$(pwd)/saves:/saves"` (or named volume `-v merchant-league-saves:/saves`) when running the local Club Mode container (touching only `/saves`), or Docker with its port bound to `127.0.0.1` only for the stand-alone harness.
- **Guards.** Every Testnet connection must report the Testnet's network id. A CI tripwire fails on any Mainnet hostname written in the repository outside vendored code, and a second one fails on copy that frames the game as a source of income. Review covers what a word list can't see.

See [`SECURITY.md`](SECURITY.md) for the threat model and how to report a vulnerability.

## Documentation

- [Handbook](https://mcp-tool-shop-org.github.io/merchant-league/handbook/)
- [Design v2](docs/design-v2.md): the rules, the economy and the two modes
- [Game mode protocol](docs/game-mode-protocol.md): Steward `BatchV1_1` + `Clawback` clearing, `MemoData` firewall, Ed25519 whispers, and remote `--join` sessions
- [VPS deployment](docs/vps-deployment.md): hosting `league-steward` behind Caddy 2 Auto-TLS, hardened `systemd`, and online SQLite WAL backups
- [Club mode design](docs/club-mode-design.md): offline hot-seat TUI architecture, Privacy Curtain, and save/resume contract
- [Evaluation harness](docs/eval-harness.md) & [Decision scorer](docs/decision-scorer.md): fixed-scaffold AI benchmarks, `seed-block`, blind scoring, and `report`
- [Stand-alone `xrpld` harness](docs/standalone-xrpld.md)
- [Paper test](docs/paper-test.md): the first playtests, played on paper with AI seats
- [Receipts](docs/receipts/): live Testnet checks. The Testnet is wiped periodically (for example, the 2026-11-25 reset), so older transaction hashes stop resolving afterwards; what they recorded, and the test vectors, stay the evidence.

## Support

This is a prototype under active design. Issues and ideas are welcome on the [issue tracker](https://github.com/mcp-tool-shop-org/merchant-league/issues). Tagged releases are source-only prototypes with no support guarantees. See the [CHANGELOG](CHANGELOG.md) for progress.

## License

[MIT](LICENSE).

---

<p align="center">Built by <a href="https://mcp-tool-shop.github.io/">MCP Tool Shop</a></p>
