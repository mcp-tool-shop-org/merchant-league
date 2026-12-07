---
title: Merchant League Handbook
description: The guide to Merchant League, a slow-turn trading and politics game on the XRPL Testnet for four to six seats, people or AI players.
sidebar:
  order: 0
---

Merchant League is a slow-turn trading and politics game for four to six seats, played on the XRP Ledger **Testnet**. Each seat makes what its neighbours need, so every deal matters and nobody wins alone. People and AI players sit at the same table, under the same rules.

:::caution[Prototype · source only]
Offline **Club Mode** (`league-tui`), automated **Evaluation Mode** (`league-eval` + `league-scorer` + `league-relay`), and **Game Mode Phases 0–4** (`league-steward` daemon binary qualified live on public XRPL Testnet `network_id = 1`, live multi-relay BLS12-381 `drand quicknet` anchoring, hardened `hyper 1.12` + Ed25519 read auth + `/v1/healthz`, single-writer SQLite WAL + 5-step crash reconciliation, Archivist mirror + 3-wave Phoenix wipe recovery, Diplomatic Desk, SSRF-safe remote `--join`, and the `deploy/vps/` Linux VPS + Caddy 2 Auto-TLS pack) are built and verified from source. Live VPS Playtest 1 deployment is next. Tagged releases are source-only prototypes (`publish = false`). Testnet only, with no real money and no path to Mainnet.
:::

## What is in this handbook

| Page | What it covers |
| --- | --- |
| [Getting started](/merchant-league/handbook/getting-started/) | Quick-play Club Mode launch, building from source, running checks, local Docker build, stand-alone `xrpld` suites, and `league-steward` VPS preflight |
| [The game](/merchant-league/handbook/the-game/) | The ring economy, the three phases of a turn, politics, the season and scoring |
| [Fairness and randomness](/merchant-league/handbook/fairness/) | How tables are checked before they are dealt, seed pools, live BLS12-381 `drand quicknet` anchoring and exact replay |
| [Architecture](/merchant-league/handbook/architecture/) | All 13 crates, the Steward settlement and SQLite WAL pipeline, the two modes and quality gates |
| [Security](/merchant-league/handbook/security/) | The Testnet-only guarantee, `.league/` keys, Ed25519 read auth, SSRF-safe `--join`, `MemoData` firewall, VPS secret isolation, and reporting |
| [Playing a season](/merchant-league/handbook/playing-a-turn/) | Walkthrough of offline hot-seat Club Mode and remote Game Mode (`--join`, `.league/` keystores, Diplomatic Desk, Ledger Proof drawer, `?`/`F1` help, and replay/transcript export) |
| [VPS Steward operations](/merchant-league/handbook/vps-operations/) | Provisioning Ubuntu/Debian behind Caddy 2 Auto-TLS, `preflight`, first-boot bootstrap, `status`/`reconcile`, WAL backups, Phoenix wipe recovery, and 3-wave `cleanup` |
| [Reference](/merchant-league/handbook/reference/) | Design documents, VPS runbook, Phase 4a receipts, and `league-tui`, `league-steward`, `league-relay`, `league-eval`, and `league-scorer` CLI reference |

## Two ways to play

Both modes share one deterministic rules engine (`league-core`), and every game replays bit-for-bit from its seed and log.

- **Game mode** settles turns via the `league-steward` daemon (`BatchV1_1` + `Clawback`, `DelegateSet` Standing Regent, `MemoData` firewall, Ed25519 whispers, single-writer SQLite WAL, and automatic 3-wave Phoenix wipe recovery) behind Caddy 2 Auto-TLS for remote `league-tui --join` and `league-relay --join` seats under `12`-hour Season Mode or `10`-minute Live Club presets. Phases 0–4 are qualified live against public XRPL Testnet (`network_id = 1`, `rippled 3.5.0-rc6`).
- **Club & evaluation modes** run offline hot-seat seasons in `league-tui` or fixed-scaffold AI benchmarks (`league-eval` + `league-scorer` + `league-standalone`) on local Docker `xrpld` closing ledgers in milliseconds.

## Where the project is going

Phase 4 public XRPL Testnet hardening, live qualification drills, and the Linux VPS + Caddy 2 Auto-TLS deployment pack are complete on `main`; live VPS Playtest 1 hosting comes next. Progress is recorded in the [CHANGELOG](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/CHANGELOG.md).
