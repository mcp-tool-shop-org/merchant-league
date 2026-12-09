# Security

## Scope

Merchant League plays only on the XRPL **Testnet**. Test XRP and the game's tokens have no value, and the game's ledger client refuses to connect to any other network. (The stand-alone harness used for evaluation runs connects only to a private local node.) There is no real money anywhere in the game.

That still leaves things worth protecting:

- **Players' session keys and Testnet seeds.** In Game Mode (`league-tui --join` / `league-relay --join`), per-`(table_id, seat)` Ed25519 session keys stay strictly on the player's machine inside the git-ignored `.league/` folder under `--save-dir` and are never logged or printed. On a `league-steward` host, table XRPL keyrings and Master Treasury seeds must live outside `--data-dir` and outside any git repository (`0600` permissions under `/etc/merchant-league/`).
- **Committed orders, firewalls, and transport.** A seat's sealed orders stay hidden until Phase-3 reveal, and secret types redact themselves in debug output. In Game Mode (`league-steward`), Phase-2 commits use `PREIMAGE-SHA-256` escrows and a strict `MemoData` ingress firewall (dropping transactions from unseated accounts or carrying non-64-hex `MemoData`), while `league-steward` binds strictly to loopback behind Caddy 2 Auto-TLS with Ed25519 signed seat reads/writes (`±60s` skew, `512`-nonce replay cache) and SSRF-guarded `--join` clients.
- **Fairness.** A roll must not be predictable or steerable by any player, by the studio, or by the randomness beacon's operators.
- **The Testnet-only guarantee.** Any path that could reach Mainnet is a security bug.

## Supported versions

| Version | Supported |
| --- | --- |
| `0.5.x` (latest prototype on `main`) | Yes |
| `< 0.5.0` | No |

Security fixes land on `main` and ship in the next release.

## Reporting

Please report vulnerabilities privately — **never in a public issue** — using either:

- **GitHub Security Advisories:** [New Security Advisory](https://github.com/mcp-tool-shop-org/merchant-league/security/advisories/new)
- **Email:** `64996768+mcp-tool-shop@users.noreply.github.com`

Include what you found, steps to reproduce it, and its potential impact.

### Response SLAs

- **48 hours:** Initial acknowledgement of your report.
- **7 days:** Triage, severity assessment, and scope confirmation.
- **30 days:** Target remediation for confirmed critical and high-severity issues.
- **90 days:** Coordinated public disclosure window (or earlier once a fix is published).

## Threat model, in short

| Threat | Defence |
| --- | --- |
| The client is pointed at Mainnet | The game's ledger client names only Testnet endpoints, and every connection must report network id 1; the stand-alone harness accepts only its private node (network id 21337, on loopback); a CI tripwire fails on Mainnet hostnames written in the repository |
| A player biases a roll by not revealing | A seat that commits but does not reveal loses its secret actions for the turn; there is never a re-roll |
| The last player to reveal sees the outcome first | No seat's reveal feeds the randomness. Game Mode verifies `drand quicknet` BLS12-381 signatures (`blst`) offline for post-commit beacon rounds in both live Steward sweeps and `.replay.json` replays; Evaluation Mode runs use a `(table_id, turn)`-bound sealed verifiable random function |
| A player makes many free accounts | Planned for public ranked queues: verified matchmaking credentials, seasonal aliases, and wealth-funnel detection |
| A seed, session key, or personal detail leaks into logs | Secret types redact themselves across all log levels; `.league/` is git-ignored and never logged; `league-steward` refuses seed files inside `--data-dir` or git repos, redacts `X-Game-Signature` in Caddy logs, isolates `/etc/merchant-league` from SQLite WAL backups, and scrubs transcripts when `--export-transcript` is requested |

## Dependency advisories

- **2026-11-17:** the site's npm audit (CI, "Site build" step) carries one reviewed, time-boxed exception in `.github/audit-allowlist.json`: GHSA-fc5q-39xc-vjpf (npm id 1247710, picomatch `<=4.0.7`, ReDoS, high, no patched release yet), expiring 2026-12-17. picomatch reaches this repo only through the static-site build toolchain (astro, vite, tinyglobby); exploiting it needs an attacker-supplied glob, every glob in our site config is our own, and the site ships static HTML, so nothing uses picomatch at run time. The exception stops applying at its expiry, if the advisory's range changes, or once npm reports a fix, and it is removed in the PR that bumps picomatch. Every other high or critical advisory still fails CI.
