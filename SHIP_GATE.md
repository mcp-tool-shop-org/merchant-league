# Ship Gate

> No repo is "done" until every applicable line is checked.
> Copy this into your repo root. Check items off per-release.

**Tags:** `[all]` every repo · `[npm]` `[pypi]` `[vsix]` `[desktop]` `[container]` published artifacts · `[mcp]` MCP servers · `[cli]` CLI tools

---

## A. Security Baseline

- [x] `[all]` SECURITY.md exists (report email, supported versions, response timeline) — executed by `npx @mcptoolshop/shipcheck security-docs` (A1: present + reporting contact, not an empty stub) (2026-11-17: reporting through GitHub security advisories; supported-versions section; `shipcheck security-docs` run on this branch: passed)
- [x] `[all]` README includes threat model paragraph (data touched, data NOT touched, permissions required) — executed by `npx @mcptoolshop/shipcheck security-docs` (A2: trust/threat-model section present + non-empty; *quality* is not machine-checkable) (2026-11-17: README "Security and data": what it touches, what it does not, permissions)
- [x] `[all]` No secrets, tokens, or credentials in source or diagnostics output — executed by `npx @mcptoolshop/shipcheck secrets` (scans every publishable tarball; matches redacted; not a manual attestation) (2026-11-17: `shipcheck secrets` has no publishable tarball to scan here (skipped); checked instead by the identity scan, CLEAN on the tracked tree, and the relay reads its key only from the environment and redacts errors and panics)
- [x] `[all]` No telemetry by default — state it explicitly even if obvious (2026-11-17: stated in the README and the handbook security page)

### Default safety posture

- [x] `[cli|mcp|desktop]` Dangerous actions (kill, delete, restart) require explicit `--allow-*` flag (2026-11-17: league-relay makes no OpenRouter call without `--live`, which also needs a credit cap; its local seats need `--cap-gpu-secs` and reach only loopback or `--allow-vm-host` addresses)
- [x] `[cli|mcp|desktop]` File operations constrained to known directories (2026-11-17: league-relay writes only inside the `--game-dir` it is given, and `prebook-check` only inside a fresh temporary folder)
- [ ] SKIP: not an MCP server — `[mcp]` Network egress off by default
- [ ] SKIP: not an MCP server — `[mcp]` Stack traces never exposed — structured error results only

## B. Error Handling

- [x] `[all]` Errors follow the Structured Error Shape: `code`, `message`, `hint`, `cause?`, `retryable?` (2026-11-30: `league-error::StructuredError` + `ToStructuredError` shared across `league-core`, `league-gen`, `league-ledger`, `league-standalone`, `league-steward` daemon, `league-relay`, and `league-tui::host::TuiError` with secret-scrubbed output)
- [x] `[cli]` Exit codes: 0 ok · 1 user error · 2 runtime error · 3 partial success (2026-11-30: `league-relay` exits `0`/`1`/`2`/`3` with `TurnLocked` carrying its own distinct `4` (`#21`); `league-tui` exits `0`/`1`/`2`/`3`; `league-steward` exits `0` ok, `1` user/guard refusal, `2` runtime/healthcheck failure; all covered by unit tests)
- [x] `[cli]` No raw stack traces without `--debug` (2026-12-01: `league-relay` and `league-tui` print one secret-redacted panic line by default and gate redacted panic backtraces strictly on `--debug`)
- [ ] SKIP: not an MCP server — `[mcp]` Tool errors return structured results — server never crashes on bad input
- [ ] SKIP: not an MCP server — `[mcp]` State/config corruption degrades gracefully (stale data over crash)
- [ ] SKIP: not a desktop app — `[desktop]` Errors shown as user-friendly messages — no raw exceptions in UI
- [ ] SKIP: not a VS Code extension — `[vscode]` Errors surface via VS Code notification API — no silent failures

## C. Operator Docs

- [x] `[all]` README is current: what it does, install, usage, supported platforms + runtime versions (2026-12-06: v0.5.2 source-only prototype, Club Mode + Eval Mode + Game Mode Phases 0–4 live public XRPL Testnet qualification & Linux VPS + Caddy 2 pack, Rust 1.100.0, platforms)
- [x] `[all]` CHANGELOG.md (Keep a Changelog format) (2026-12-06: v0.5.2 section + Unreleased)
- [x] `[all]` LICENSE file present and repo states support status (2026-11-30: MIT; README states source-only prototype, no published binaries/containers, no support guarantees)
- [x] `[cli]` `--help` output accurate for all commands and flags (2026-12-06: `league-tui`, `league-relay` including `--schema-profile`, `league-eval`, `league-scorer`, and `league-steward` including `reconcile` and `cleanup --dry-run` match handbook reference)
- [x] `[cli|mcp|desktop]` Logging levels defined: silent / normal / verbose / debug — secrets redacted at all levels (2026-11-19: `silent`, `normal`, `verbose`, and `debug` via `--log-level`, `-q`, `-v`, `--debug`, and `LEAGUE_LOG_LEVEL` across `league-relay` and `league-tui`; credentials, API keys, XRPL seeds, and sealed JSON keys are redacted at all levels, while `league-tui` suppresses alternate-screen writes, never passes player secrets — PINs, Vault notes, dealt mandates, staged orders, or commit salts — to logger or panic lines, and gates redacted panic backtraces on `--debug`; proven by `league_relay` `log_level_flags_and_env_precedence_and_conflicts` / `planted_secrets_redacted_at_{silent,normal,verbose,debug}_level` / `debug_flag_gates_redacted_panic_backtrace` and `league_tui` `tests::real_session_all_four_log_levels_and_panic_hook_emit_no_private_values_and_suppress_alt_screen` / `tests::panic_hook_restores_terminal_prints_one_redacted_line_and_gates_backtrace_on_debug`)
- [ ] SKIP: not an MCP server — `[mcp]` All tools documented with description + parameters
- [x] `[complex]` HANDBOOK.md: daily ops, warn/critical response, recovery procedures (2026-12-03: `docs/vps-deployment.md` and the 9-page Starlight handbook including `vps-operations.md` cover `league-steward` daily VPS + Caddy 2 operations, `/v1/healthz` checks, `reconcile`, SQLite WAL backup/restore, Testnet wipe Phoenix recovery, and 3-wave `cleanup --dry-run`)

## D. Shipping Hygiene

- [x] `[all]` `verify` script exists (test + build + smoke in one command) (2026-11-19: scripts/verify.sh: fmt, Clippy, tests, the two tripwires and their controls; coverage, `cargo audit`, the site build, and the held Club Mode container smoke gate on Linux with POSIX `python3` when their tools are installed; the stand-alone `xrpld` Docker harness and the Atlas check run only in CI)
- [x] `[all]` Version in manifest matches git tag — executed by `npx @mcptoolshop/shipcheck manifest` (D2: manifest version not behind the newest released tag; `--expect <ver>` for a strict release-time match) (2026-12-06: `shipcheck manifest` reads npm/PyPI manifests only, so checked by hand: Cargo workspace `0.5.2`, `publish = false`, matching `v0.5.2` tag on release)
- [x] `[all]` Dependency scanning runs in CI (ecosystem-appropriate) — executed by `npx @mcptoolshop/shipcheck ci` (D3: a recognized scanner is *configured* in CI, or dependabot is present) (2026-11-17: cargo audit --deny warnings for the Cargo tree and `npm audit --audit-level=high` for the site, both in CI; `shipcheck ci` passes)
- [x] `[all]` No known high/critical vulnerabilities in any dependency tree, and Dependabot alerts are enabled — executed by `npx @mcptoolshop/shipcheck deps` (the OUTCOME: audits **every** tree incl. subtrees, not just the root; `ci` only proves a scanner is configured) (2026-11-17: cargo audit in CI; site npm audit 0; Dependabot alerts enabled)
- [ ] SKIP: optional; the org rule restricts the update bot, and Dependabot alerts are on — `[all]` Automated dependency **update** mechanism exists <!-- soft/optional: the org rule restricts the auto-PR bot (CI minutes), NOT alerts. The security outcome is enforced by `shipcheck deps`; the update bot is optional. -->
- [ ] SKIP: no npm or PyPI package (Rust workspace, `publish = false`) — `[npm]` Published via OIDC trusted publishing with `--provenance` — executed by `npx @mcptoolshop/shipcheck ci` (config/intent; `--registry <pkg>` also confirms the attestation on npm)
- [ ] SKIP: no npm or PyPI package (Rust workspace, `publish = false`) — `[npm]` **Every publishable package** passes `npx @mcptoolshop/shipcheck pack` — `npm pack --dry-run` on each workspace package includes README.md + LICENSE and all `files[]` entries resolve (executed check, not a manual attestation; in a monorepo it verifies all packages, not just the root)
- [ ] SKIP: no npm or PyPI package (Rust workspace, `publish = false`) — `[npm]` `engines.node` set · `[pypi]` `python_requires` set — executed by `npx @mcptoolshop/shipcheck manifest` (D6, checked per publishable package)
- [ ] SKIP: no npm or PyPI package (Rust workspace, `publish = false`) — `[npm]` Lockfile committed · `[pypi]` Clean wheel + sdist build — lockfile executed by `npx @mcptoolshop/shipcheck manifest` (D7); the pypi wheel/sdist build is not yet executed
- [ ] SKIP: not a VS Code extension — `[vsix]` `vsce package` produces clean .vsix with correct metadata
- [ ] SKIP: not a desktop app — `[desktop]` Installer/package builds and runs on stated platforms

## E. Identity (soft gate — does not block ship)

- [x] `[all]` Logo in README header (2026-11-17: brand logos/merchant-league/readme.png, brand#118)
- [x] `[all]` Translations (polyglot-mcp, 8 languages) (2026-12-03: refreshed for v0.5.0 via local TranslateGemma + `.polyglot-pins.json`, keeping `Merchant League` in every title and verifying 0 lost spans across all 7 translated READMEs)
- [x] `[org]` Landing page (@mcptoolshop/site-theme) (2026-12-06: `site/` landing page + 9-page Starlight handbook refreshed for v0.5.2 including `vps-operations.md`, remote `--join` turn guide, and local-model serving/diagnostics reference)
- [x] `[all]` GitHub repo metadata: description, homepage, topics (2026-12-01: description updated for Phases 0–4 public XRPL Testnet + Caddy 2 VPS, homepage and 11 topics verified)

---

## Gate Rules

**Hard gate (A–D):** Must pass before any version is tagged or published.
If a section doesn't apply, mark `SKIP:` with justification — don't leave it unchecked.

**Soft gate (E):** Should be done. Product ships without it, but isn't "whole."

**Executed vs attested.** `shipcheck audit` only *counts these checkboxes* — it does not read your repo, so a box can be green while the fact is false. The lines that say **"executed by `npx @mcptoolshop/shipcheck <gate>`"** are backed by a command that reads the real artifact and exits 1 on the real defect. Run those gates (they are wired into shipcheck's own `verify`); don't just tick their boxes. Executed today: **A1/A2** (`security-docs`), **A3** (`secrets`), **D2/D6/D7** (`manifest`), **D3-config + OIDC/provenance** (`ci`), **real vulnerabilities + alerting** (`deps`), **D5** (`pack`), plus front-door (`front-door`) and dogfood freshness (`dogfood`). Every other line is still an attestation you are vouching for. Note the two dependency layers: `ci` proves a scanner is *configured*; `deps` proves there are *no known vulnerabilities* — a repo can pass the first while failing the second.

**Checking off:**
```
- [x] `[all]` SECURITY.md exists (2026-02-27)
```

**Skipping:**
```
- [ ] `[pypi]` SKIP: not a Python project
```
