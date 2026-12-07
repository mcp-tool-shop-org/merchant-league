# Merchant League

A slow-turn multiplayer trading and politics game for 4 to 6 seats, played on the XRPL **Testnet** (`network_id = 1`). Every move is a ledger transaction, and every Testnet reset triggers recovery or ends a season. The v2 design is in `docs/design-v2.md`; Game Mode protocol in `docs/game-mode-protocol.md`; Evaluation Mode harness in `docs/eval-harness.md`; decision scorer in `docs/decision-scorer.md`; Linux VPS + Caddy 2 Auto-TLS deployment runbook in `docs/vps-deployment.md`.

**Status: prototype (`v0.5.2`, `publish = false`).** Offline **Club Mode** (`league-tui`), automated **Evaluation Mode** (`league-eval`, `league-scorer`, `league-relay`), and **Game Mode Phases 0–4** (`league-steward` + `league-tui --join` + `league-relay --join` + `deploy/vps/`, qualified live against public XRPL Testnet `network_id = 1`) are built; live VPS Playtest 1 comes next.

## Hard rules (non-negotiable)

- **Testnet only. No Mainnet code path, ever.** The only endpoints in the code are the Testnet ones in `league-ledger`. Every connection passes `require_testnet` (network id 1) before anything else is sent; a server reporting any other id, or none, is refused.
  - **The tests are the guarantee.** `cargo test` proves `TESTNET_NETWORK_ID` is 1, that `require_testnet` accepts only `Some(1)`, and that `Some(0)`, `None` and every other id are refused. A change that lets another network through fails the tests.
  - **Every way to reach the ledger is tested.** Each public constructor of a ledger client (`Testnet::connect`, `Testnet::connect_failover`, and `Testnet::with_transport`) has a test showing it refuses network id 0 and a missing id before any submit or faucet call. **A new constructor needs the same test**, in the same change.
  - **The grep is a tripwire.** `scripts/check-testnet-only.sh` fails CI on a Mainnet or Devnet host written in plain text anywhere in the repository except `vendor/` (any host on Ripple's own domain, where the Testnet's rippletest.net is not; named clusters, providers and explorers, any URL that says mainnet or livenet). It can't see a host assembled at compile time or a provider it doesn't list; review catches those.
  - **No allow markers.** A line that trips a tripwire is reworded or removed, never marked.
- **No real-money language.** Game words only: marks, table coin, goods, purse, caravan, merchant. Ordinary trading language is fine ("buy in Varn", "sell at a profit"). Never buy-in, cash out, payout (or "pay out", so write "pay from"), invest, wallet value, withdraw funds, earn or win money. `scripts/check-copy.sh` is a tripwire for those in the crates, docs, site source (`site/src`), README and SECURITY.md, including a phrase split across two lines; it also catches wagering, jackpots, deposits of funds and prices in real currencies. Saying there is no real money is allowed (no, not, never, without). A word list can't catch every phrasing, so review is the rest of the check. Third-party licence files under `crates/` (exact names only: `LICENSE`, `LICENSE.md`, `LICENSE.txt`, `LICENSE-MIT`, `LICENSE-APACHE`, `LICENSE-xrpl.js` and `LICENSE-rippled`; a new one is added by name) are skipped because they must stay verbatim. There are no allow markers: a line that trips the check is reworded.
  - The Director ruled on 2026-11-14 that ordinary trading words, such as profit, selling at a profit or buying in a town, are game language and stay allowed. "Real profit" stays banned, as do earning or winning money, cash out, payout and withdrawing funds.
- **Guards are tested.** `scripts/test-guards.sh` plants every pattern, by appending a line and by replacing one, and checks each verdict, with near misses that must pass. A new pattern gets a failing case and a near miss there.
- **One faucet call per player per season.** Keep the seed on the player's machine (`.league/`, git-ignored) and Steward secrets in `/etc/merchant-league/` (never inside `STEWARD_DATA_DIR` or any git repo). On HTTP 429, wait and retry with backoff; never loop.
- **Secrets never print.** Seeds, dice secrets and keys are redacted in `Debug` output and never logged.
- **Resets are designed in.** The announced-reset list and the ledger-went-backwards check live in `league-season`, ported from xrpl-lab's `resets.py`. A new announced reset is added in xrpl-lab, xrpl-camp, sovereignty and here.
- **Only XRPL features enabled on Mainnet.** After a reset the Testnet's amendments are set to match Mainnet's, so a Testnet-only feature could vanish. Check the amendment status before using a new transaction type.

## Toolchain

- `rust-toolchain.toml` pins Rust `1.100.0` (with `rustfmt`, `clippy`, `llvm-tools-preview`). Check the stable channel when bumping; never write a version from memory. A new stable lands by PR.
- Edition 2024 throughout (`Cargo.toml` workspace).
- `vendor/` holds patched third-party crates (`xrpl-rust`, `vrf-r255`) wired via `[patch.crates-io]` so `--locked` offline builds stay reproducible; `site/` holds the Astro + Starlight landing page and handbook (Node 22).

## Workflow & Verification Gates

- Branch per change; one PR per milestone. Once a PR's head is sent for merge, push nothing more to it.
- Stage files explicitly. Never `git add .` or `git add -A`.
- Run `bash scripts/verify.sh` before pushing, or run the individual CI gates (`.github/workflows/ci.yml`):
  - `cargo fmt --all --check`
  - `cargo clippy --all-targets --workspace --locked -- -D warnings`
  - `cargo test --workspace --locked` (CI also runs `--doc` separately and `cargo llvm-cov --workspace --locked --lcov --output-path lcov.info` with `--fail-under-lines 92`; `scripts/verify.sh` checks `--fail-under-lines 90`)
  - No-std target gate: `cargo build -p league-error -p league-seat-types -p league-seat-ui --target thumbv7em-none-eabi --locked`
  - Standalone host/gen/relay feature & dependency isolation checks (`cargo tree ... --locked` ensuring `league-core/engine-internals` is not enabled by `league-tui`/`league-gen`/`league-relay`/`league-eval`, and `league-ledger`/`league-seat-types`/`league-seat-ui` never depend on `league-core`)
  - Guard scripts: `bash scripts/check-testnet-only.sh`, `bash scripts/check-copy.sh`, and `bash scripts/test-guards.sh`
  - Atlas: `npx --yes @dogfood-lab/atlas@1.28.0 check` (after committing; new files need `atlas map` and a commit)
  - Site & npm audit allowlist: in `site/`, `npm ci --no-fund --no-audit`, `node --test ../scripts/check-audit-allowlist.test.mjs`, `npm audit --audit-level=high --json`, `node ../scripts/check-audit-allowlist.mjs ... .github/audit-allowlist.json`, and `npm run build`
  - Stand-alone `xrpld` harness & Club Mode container smoke gate (Linux + Docker): `LEAGUE_XRPLD_LIVE=full timeout 480 cargo test -p league-standalone -p league-steward --locked -- --nocapture --test-threads=1` and `bash scripts/smoke-container.sh`
- Advisories are fixed by upgrading or patching, never ignored (`cargo audit --deny warnings`, no `--ignore`).
- Coverage: CI enforces `--fail-under-lines 92` (patch coverage >= 90% via Codecov). Never lower the floor.

## Current Prototype Status (`v0.5.2`)

- **Club Mode:** Offline `4–6` seat hot-seat terminal season in `league-tui` (Lobby, privacy curtain with optional PINs, timed turns, `?`/`F1` help modal, mid-turn save/resume, accessibility `NO_COLOR`/`--screen-reader`, end-of-season scoreboard and replay export).
- **Evaluation Mode:** `league-eval`, `league-scorer`, and `league-relay` (`talk` and `--communication silent`, scripted baselines, 4-seat Latin-square `seed-block` manifests with `--init-turn0` forks, checkpoint-verified blind scoring, and seed-clustered `report` with joined mechanism summaries and `--seed-block` coverage).
- **Game Mode (Phases 0–4):** `league-steward` (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` clearing, `DelegateSet` Standing Regent, `MemoData` firewall, live `drand quicknet` BLS12-381 anchoring, `hyper 1.12` + Ed25519 read-auth server, SQLite WAL + 5-step crash reconciler, Archivist mirror + 3-wave Phoenix wipe recovery, remote `--join` (`league-tui` & `league-relay`), and `deploy/vps/` Linux VPS + Caddy 2 Auto-TLS units.

## Crates (13-crate workspace in `Cargo.toml`)

| Crate | Holds |
| --- | --- |
| `league-core` | Pure-state simultaneous turn engine, contract semantics, scoring, replay, offline `drand quicknet` verification, `ClubHost`, and `EvalHost`. |
| `league-error` | `#![no_std]` structured error envelope and credential/secret scrubber. |
| `league-seat-types` | `#![no_std]` seat-safe observations, preview DTOs, turn intents, and terminal view models. |
| `league-seat-ui` | `#![no_std]` renderer for Club Mode and remote Game Mode screens, Diplomatic Desk, ledger drawer, and accessibility modes. |
| `league-gen` | Seeded `4..=6` converter-ring table generator, LP feasibility filter, commodity glossary, and seed pools. |
| `league-ledger` | XRPL Testnet client (`network_id = 1` enforced), multi-endpoint RPC failover, and 8-amendment verification. |
| `league-season` | Announced Testnet reset list and `ledger_went_backwards` / wipe detection. |
| `league-standalone` | Stand-alone `xrpld` container harness and ledger conformance suite. |
| `league-steward` | Production Game Mode Steward daemon (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` clearing, SQLite WAL, Phoenix recovery, and HTTPS/loopback API server. |
| `league-relay` | Automated AI-seat HTTP relay (`local`/`openrouter`), Ed25519 whisper relay with `IntentHeader`s, SSRF-safe remote `--join`, and `eval_mode` arms. |
| `league-eval` | Evaluation Mode driver (`play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, `report`). |
| `league-scorer` | Arm-blind deterministic CPU decision scorer (`candidates`, `score`) with zero dependency on `league-eval` or `league-relay`. |
| `league-tui` | Terminal host binary owning `ClubHost` for offline Club Mode and remote `--join` Game Mode sessions. |
