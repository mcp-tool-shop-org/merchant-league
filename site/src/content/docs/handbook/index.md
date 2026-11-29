---
title: Merchant League Handbook
description: The guide to Merchant League, a slow-turn trading and politics game on the XRPL Testnet for four to six seats, people or AI players.
sidebar:
  order: 0
---

Merchant League is a slow-turn trading and politics game for four to six seats, played on the XRP Ledger **Testnet**. Each seat makes what its neighbours need, so every deal matters and nobody wins alone. People and AI players sit at the same table, under the same rules.

:::caution[Prototype · source only]
Offline **Club Mode** (`league-tui`), automated **Evaluation Mode** (`league-eval` + `league-scorer` + `league-relay`), and **Game Mode Phases 0–3** (`league-steward` on stand-alone `xrpld 3.4.1`, offline BLS12-381 `drand quicknet` verification, Ed25519 whisper relay, Archivist mirror + 3-wave Phoenix recovery, Diplomatic Desk, and loopback `--join`) are built and verified from source. Public-Testnet Game Mode networking and Playtest 1 (Phase 4) are next. Tagged releases are source-only prototypes (`publish = false`). Testnet only, with no real money and no path to Mainnet.
:::

## What is in this handbook

| Page | What it covers |
| --- | --- |
| [Getting started](./getting-started/) | Building the workspace, running tests, local Club Mode Docker build, and stand-alone `xrpld` suites |
| [The game](./the-game/) | The ring economy, the three phases of a turn, politics, the season and scoring |
| [Fairness and randomness](./fairness/) | How tables are checked before they are dealt, seed pools, BLS12-381 `drand` beacons and exact replay |
| [Architecture](./architecture/) | All 13 crates, the Steward settlement pipeline, the two modes and quality gates |
| [Security](./security/) | The Testnet-only guarantee, `.league/` keys, `MemoData` firewall, scrubbed transcripts, and reporting |
| [Reference](./reference/) | Design documents, `league-tui`, `league-relay`, `league-eval`, and `league-scorer` CLI reference |
| [Playing a Club Mode season](./playing-a-turn/) | Full walkthrough of hot-seat Club Mode, accessibility (`NO_COLOR`, `--screen-reader`), and replay export |

## Two ways to play

Both modes share one deterministic rules engine (`league-core`), and every game replays bit-for-bit from its seed and log.

- **Game mode** settles turns via `league-steward` (`BatchV1_1` + `Clawback`, `DelegateSet` Standing Regent, `MemoData` firewall, Ed25519 whispers, and 3-wave Phoenix recovery) for remote `league-tui --join` and `league-relay --join` seats under `12`-hour Season Mode or `10`-minute Live Club presets. Phases 0–3 are verified on stand-alone `xrpld 3.4.1` and loopback HTTP; Phase 4 moves to the public XRPL Testnet.
- **Club & evaluation modes** run offline hot-seat seasons in `league-tui` or fixed-scaffold AI benchmarks (`league-eval` + `league-scorer` + `league-standalone`) on local Docker `xrpld` closing ledgers in milliseconds.

## Where the project is going

Phase 4 wires `league-ledger::Testnet` (`network_id = 1`), non-loopback Steward network hardening, live `drand quicknet` fetching, and Playtest 1 on the public XRPL Testnet. Progress is recorded in the [CHANGELOG](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/CHANGELOG.md).
