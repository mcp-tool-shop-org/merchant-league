---
title: Security
description: The Testnet-only guarantee, how Merchant League protects keys, memos, whispers, and transcripts, the stand-alone harness limits, and how to report a vulnerability.
sidebar:
  order: 5
---

Merchant League plays only on the XRPL **Testnet**. Test XRP and the game's tokens have no value, and there is no real money anywhere in the game. That still leaves real invariants worth protecting: players' session keys, committed orders, prompt-injection boundaries, the fairness of randomness, private transcript scrubbing, and the Testnet-only guarantee itself.

## The Testnet-only guarantee

- `league-ledger` names only Testnet endpoints, and every connection must report the Testnet's network id (`1`) via `require_testnet` before a second request is sent.
- A CI tripwire (`scripts/check-testnet-only.sh`) fails on any Mainnet or Devnet hostname written in the repository outside vendored code, backed by planted controls in `scripts/test-guards.sh`.
- Any path that could reach Mainnet is treated as a security bug.

## Keys, secrets, and firewalls

- **Players' Game Mode session keys (`.league/`):** In Game Mode (`league-tui --join` / `league-relay --join`), per-`(table_id, seat)` Ed25519 session keys stay strictly on the player's machine inside the git-ignored `.league/` directory under `--save-dir` and are never logged or printed. On Windows, place `--save-dir` inside a user-owned folder because `.league/` inherits its parent folder's NTFS permissions.
- **Committed orders & `MemoData` firewall:** Secret types redact themselves in debug output. In Game Mode (`league-steward`), Phase-2 commits use `PREIMAGE-SHA-256` escrows and a strict `MemoData` ingress firewall that drops any transaction from unseated accounts or carrying non-64-hex `MemoData` before anything reaches engine state or prompts.
- **Off-ledger whispers & opt-in transcripts:** Whispers are Ed25519-signed with monotonic `envelope_seq`, use a closed 5-variant typed `IntentHeader`, escape untrusted bodies (`<= 120` words), and release on discrete sub-round tick barriers. Transcript export is **off by default**; when explicitly requested (`--export-transcript` or End-of-Season Tab 4 `t`), `scrub_personal_details` redacts emails, phone numbers, ID/card numbers, home paths, URLs/IPs, handles, and self-identified names before writing to disk.
- **Offline Club Mode saves:** `--save-dir` separates public `club-<id>.save.json` from private `club-<id>.seal` (automatically wiped on verified replay export). All four log levels (`silent`/`normal`/`verbose`/`debug`) redact credentials, XRPL seeds, and sealed JSON keys, and never log PINs, Vault notes, mandates, or commit salts.
- **AI relay keys & caps:** `league-relay` reads OpenRouter keys only from `OPENROUTER_API_KEY`, refuses key-like CLI flags and keys in seat files, requires `--live` plus `--cap-credits` for OpenRouter, and requires loopback or explicit `--allow-vm-host` plus `--cap-gpu-secs` for local seats.
- **Phase 4 non-loopback hardening (queued):** Currently, remote `--join` and `StewardLoopbackServer` are strictly loopback-only (`127.0.0.1`, `[::1]`, `localhost`). Before exposing tables beyond loopback on public Testnet (Phase 4), strict URL parsing (rejecting `@` userinfo) and Ed25519 auth on seat-private `GET` routes will be enforced.

## The stand-alone harness

The training-mode and Game Mode qualification harness runs one pinned `xrpld` image in Docker inside fixed limits:

- exact image tag and manifest digest (`xrplf/xrpld:3.4.1`), and nothing else;
- at most one container per machine;
- `2` CPUs, `2 GB` of memory, and no swap;
- in-memory scratch disk (`512 MB` default, capped near `5 GB`), with no host folders mounted;
- port bound to `127.0.0.1` only;
- self-expiry after at most `10` minutes and automatic cleanup on every exit path (plus startup sweep of any container left by an abrupt kill).

Before talking to the node, the harness confirms stand-alone `network_id == 21337` and refuses Testnet and Mainnet.

## No telemetry

Nothing is sent anywhere except the calls a mode explicitly needs: XRPL Testnet (or stand-alone loopback `xrpld`), a public `drand` beacon, and — when explicitly configured in the relay — OpenRouter or allowed local model servers. Offline Club Mode makes zero network calls.

## Threats and defences

| Threat | Defence |
| --- | --- |
| Client pointed at Mainnet | `league-ledger` allows only Testnet endpoints with `network_id = 1`; stand-alone harness accepts only loopback `network_id = 21337`; CI tripwire blocks Mainnet/Devnet hostnames |
| On-ledger memo or whisper prompt injection | `MemoFirewall` accepts only 64-hex digests from seated accounts; off-ledger whispers verify Ed25519 signatures, bound bodies to 120 words, escape untrusted text, and batch-release on tick barriers |
| A player biases a roll by not revealing | A seat that commits without revealing forfeits its secret actions for the turn; there is never a re-roll |
| Last-revealer advantage on randomness | No seat's reveal feeds the beacon. Game Mode verifies `drand quicknet` BLS12-381 signatures (`blst`, `#29`) for post-commit rounds (`#51`) offline in both live sweeps and `.replay.json` replays; Eval Mode uses a `(table_id, turn)`-bound sealed VRF (`#50`) |
| Seed, key, or personal detail leaks into logs/transcripts | Secret types redact themselves; `.league/` is git-ignored and never logged; transcript export is off by default and runs `scrub_personal_details` when requested |
| Multi-account sybil farming (Phase 4) | Planned for public-Testnet ranked queues: matchmaking credentials, seasonal aliases, and wealth-funnel detection |

## Reporting a vulnerability

Report it privately through GitHub's security advisories for the repository ("Report a vulnerability" on the [Security tab](https://github.com/mcp-tool-shop-org/merchant-league/security)), not in a public issue. Include what you found, how to reproduce it, and what it could let someone do. We aim to acknowledge reports within a week.
