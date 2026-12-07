---
title: Fairness and randomness
description: How Merchant League checks every table before it is dealt, keeps its seed pools apart, draws randomness nobody can steer, and replays every game exactly.
sidebar:
  order: 3
---

## Checked tables

Every table is generated from a seed by `league-gen` and checked before it is dealt. A table that fails one of these checks is thrown away, and the generator tries again:

- **Starting value.** The generator solves a linear program over the table and prices every seat's starting position at its shadow prices. Every seat must sit within **3%** of the table's average.
- **What a seat adds to every group.** A second measure values each seat by what it adds to every possible group of seats (its Shapley value). Every seat must sit within **7%** of the average by that measure too. This catches a seat that holds a bottleneck for a small group, which the first measure can miss.
- **No self-sufficient pairs.** One or two seats can never cover their own upkeep.

Two more properties are proved by the generator's tests over hundreds of seeds per table size, rather than checked on each table: three seats cover at most one member's upkeep, and at a five- or six-seat table four seats cover at most two members'. The gate tests also require that at least 90% of generated tables, over 600 seeds per table size, give the seats different rankings of their best trades, so play does not collapse into one obvious move.

The generator's version is recorded with every table, and the tests pin a digest of a known table, so a change to the generator cannot pass unnoticed.

## Seed pools

Seeds are split into pools that never overlap, and setup refuses a table whose stated purpose doesn't match its seed's pool, so training tables and evaluation tables come from separate ranges:

| Pool | Seeds | Used for |
| --- | --- | --- |
| dev | 0 to 9,999 | development and playtests |
| train | 10,000 to 999,999 | training |
| probe | 1,000,000 to 1,099,999 | probes |
| held-out | 2,000,000 to 2,099,999 | held-out evaluation |
| sealed | 2^63 and above | sealed evaluation |

Every other seed is unassigned and refused. A table's stated purpose must match its seed's pool, or setup refuses it. Sealed seeds never appear in the clear in a replay log: the log records only the pool and a digest.

## Randomness nobody can steer

The game's randomness (shocks, the closing roll and tie-breaks) comes from a beacon, never from a seat's own choices. It is built in `league-core`:

- **Game mode** takes each turn's beacon from a public [drand](https://drand.love/) round (the `quicknet` chain, `bls-unchained-g1-rfc9380`) anchored deterministically to the validated XRPL ledger consensus interval `[L_last..=L_anchor]` **after** the turn's commit deadline, so no seat can observe the round before locking its sealed orders. `league-steward` fetches rounds across 4 League of Entropy v2/v1 relays with backoff failover, and `league-core` verifies the BLS12-381 G1/G2 pairing signature offline against the pinned `quicknet` public key via `blst` (`DrandBeaconAuthStatus::Authenticated`), rejecting 1-bit signature or round tampering in both live sweeps and offline `.replay.json` replays.
- **Evaluation runs** (`Eval` mode) use a verifiable random function bound deterministically to `(table_id, turn)`. Its seed is sealed away from every seat, and anyone can verify its output against the published key afterwards.

Orders follow the same rule: each seat commits a salted hash of its sealed orders, then reveals them. A seat that commits but does not reveal loses its secret actions for that turn, and there is never a re-roll.

## Exact replay

A game replays exactly from its seed and its ordered log of commitments, reveals and beacon outputs. Replays are bit-for-bit: the tests run full seasons at four, five and six seats and check that the replay and its JSON form match. Anyone who holds the log can check the scores, the tie-breaks and every turn's state.
