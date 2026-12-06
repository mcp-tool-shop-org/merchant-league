---
title: Architecture
description: The Merchant League Rust workspace, its 13 crates, its modes, Steward settlement, and how a turn moves through the code.
sidebar:
  order: 4
---

Merchant League is a 13-crate Rust workspace (edition 2024, toolchain `1.100.0`). Unsafe code is forbidden across the workspace, and any Clippy warning fails CI.

## The crates

| Crate | Role |
| --- | --- |
| `league-core` | The rules engine. Pure state with no I/O: turn phases, contracts, scoring, whole-unit close marks, season close, exact replay, offline BLS12-381 `drand quicknet` verification (`blst`), state predicates, and isolated `ClubHost` / `EvalHost` session hosts |
| `league-error` | Shared `#![no_std]` structured error shape (`code`, `message`, `hint`, `cause?`, `retryable?`) and credential/secret text scrubber |
| `league-seat-types` | `#![no_std]` seat-safe observations, preview DTOs, turn intents, and terminal screen view models |
| `league-seat-ui` | `#![no_std]` Club Mode and Game Mode lobby, four-zone composer, Diplomatic Desk, ledger proof drawer, `NO_COLOR` / `--screen-reader` renderers, reveal, and end-of-season state machine |
| `league-gen` | Table generator: linear program, LP/Shapley fairness checks, commodity glossary, mandate deck, and disjoint seed pools |
| `league-ledger` | XRPL Testnet client built on vendored `xrpl-rust` with multi-endpoint RPC failover and 8-amendment verification. Refuses any network other than Testnet (`network_id = 1`) |
| `league-standalone` | Stand-alone `xrpld 3.4.1` harness: pinned Docker container, resource limits, and conformance suite |
| `league-steward` | Production Game Mode Steward daemon binary (`serve`, `preflight`, `status`, `reconcile`, `cleanup`, `healthcheck`), `BatchV1_1` + `Clawback` clearing, `DelegateSet` Standing Regent, `MemoData` ingress firewall, live multi-relay `drand quicknet` anchoring, hardened `hyper 1.12` + Ed25519 read-auth server (`/v1/healthz`), single-writer SQLite WAL + 5-step crash reconciler, event-sourced Archivist mirror, reserve-pool accounting, 3-wave Phoenix state rehydrator (per-seat Wave 3A), and 3-wave reserve cleanup |
| `league-season` | Testnet reset schedule registry and wipe-signal detection driving Phoenix recovery |
| `league-relay` | AI-seat HTTP relay (`local` OpenAI-compatible and `openrouter`), Ed25519 whisper relay with closed 5-variant `IntentHeader`s and ledger-anchored tick-barrier release, SSRF-safe HTTPS/loopback `--join` remote AI seats, `--preview-tool` arms, and PII-scrubbed transcript export |
| `league-eval` | Evaluation Mode harness (`play`, `branch`, `select` across `talk` and `--communication silent`, scripted baselines, 4-seat Latin-square `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, and seed-clustered `report`) |
| `league-scorer` | Arm-blind, deterministic decision scorer for Evaluation Mode (`candidates`, `score`); depends on neither `league-eval` nor `league-relay` |
| `league-tui` | Terminal host built on `ratatui`/`crossterm`: offline Club Mode (hot-seat Privacy Curtain, PINs, timed passes, save/resume, replay export) and remote Game Mode (`--join`, Diplomatic Desk, verified-on-ledger drawer, `.league/` keystore, `SeasonMode`/`LiveClub` presets, opt-in scrubbed transcripts) |

`vendor/xrpl-rust` holds `xrpl-rust` `1.3.0` with the changes listed in `vendor/xrpl-rust/VENDORED.md` (`RUSTSEC-2026-0387`, token escrows, permissioned DEX domain IDs, `chrono` removal for `RUSTSEC-2026-0543`, and `ed25519-dalek 3.0.0` for `RUSTSEC-2026-0620`), and `vendor/vrf-r255` patches `vrf-r255 0.1.0` onto `curve25519-dalek 5.1.0` (`vendor/vrf-r255/VENDORED.md`). Both are patched through `[patch.crates-io]` and are not workspace members.

## Modes, one engine

```text
                       league-gen  -->  a checked table
                                              |
                                              v
  seats' orders -->  league-core (pure state, deterministic)  -->  .replay.json
                      |                       |                       |
         Club Mode    v           Game Mode   v       Eval Mode       v
    league-tui (offline)   league-steward (Testnet/SQLite WAL)  league-eval + league-scorer
    no network calls        Caddy 2 TLS + BatchV1_1 + Clawback   fixed-scaffold benchmark
                           --join (HTTPS/loopback tui & relay)    stand-alone xrpld / pure state
```

The rules live once in `league-core`. **Game Mode Phases 0–4** qualify `league-steward` on both stand-alone `xrpld 3.4.1` and live public XRPL Testnet (`network_id = 1`, `rippled 3.5.0-rc6`) behind Caddy 2 Auto-TLS, verifying `0` milli-unit divergence against offline `replay_season` across a full 24/24-turn remote season (Drill A), `3x` OS kill WAL crash recoveries (Drill B), and live Testnet wipe + 3-wave Phoenix rehydration (Drill C), with `0` `AccountDelete` calls.

## A turn through the code

1. **Talk and market.** Seats exchange signed off-ledger whispers (with typed `IntentHeader`s released on discrete sub-round tick barriers) and post/cancel offers on the open market. In Game Mode, Phase-1 locks move IOUs into Steward custody via `Clawback` (`TransferRate = 0`); cancel-lock cuts off cancellations by validated ledger `close_time`.
2. **Commit.** Each seat submits a salted SHA-256 commitment (`PREIMAGE-SHA-256` escrow + 64-hex `MemoData` passing the Steward ingress firewall).
3. **Sweep.** `league-core` resolves the turn in deterministic integer milli-units: batch-clear offers, verify reveals / Standing Regent fallbacks, settle swaps/escrows/deliveries/workshops, cash credit notes, mint yields, collect upkeep, apply spoilage, run politics, advance shocks, and roll for close against a verified `drand quicknet` beacon (Game Mode) or VRF (Eval Mode). `league-steward` settles multi-leg deltas via `<= 8`-leg `BatchV1_1` (`tfAllOrNothing`) chunks with mandatory pre-computed inner tx hash + `ParentBatchID` + `tesSUCCESS` + `account_lines` parity verification.
4. **Record.** Every turn's inputs and beacon join the replay log (`.replay.json`) and Archivist mirror, reproducing every state bit-for-bit offline.

## The state predicates

`league-core::predicates` computes facts about one seat's position strictly from public state and that seat's own holdings: upkeep and debt, spoilage and conversion, scarcity and tariffs, coalition reach, and close marks. They never inspect another seat's private data and feed both `league-tui`'s Private Vault gauges and Evaluation Mode season metrics.

## Quality gates

- `cargo fmt --all --check`, `cargo clippy --all-targets --workspace --locked -- -D warnings`, and the full workspace test suite
- `#![no_std]` `thumbv7em-none-eabi` build gate on `league-error`, `league-seat-types`, and `league-seat-ui`, plus `cargo tree` dependency-isolation checks (`league-core` / `engine-internals` / `ratatui` guards)
- `92%` CI line-coverage floor (`cargo llvm-cov report --fail-under-lines 92`) and `90%` patch floor via Codecov OIDC
- `cargo audit --deny warnings` and site `npm audit --audit-level=high` (reviewed allowlist enforced by `scripts/check-audit-allowlist.mjs`)
- Testnet-only and no-real-money-language tripwires (`scripts/check-testnet-only.sh`, `scripts/check-copy.sh`) plus planted controls (`scripts/test-guards.sh`)
- Atlas boundary map check (`@dogfood-lab/atlas check`), full live Docker stand-alone `xrpld` + `league-steward` test suite (`LEAGUE_XRPLD_LIVE=full`), and offline Club Mode container smoke gate (`scripts/smoke-container.sh`)
