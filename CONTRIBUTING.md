# Contributing to Merchant League

Thank you for your interest in contributing to Merchant League.

## Prerequisites

- [Rust](https://rustup.rs/) (`rust-toolchain.toml` pins `1.100.0` with `rustfmt`, `clippy`, and `llvm-tools-preview`)
- Node.js 22+ and `npm` (for the landing page/handbook in `site/` and audit allowlist tests)
- Docker (optional, for running the stand-alone `xrpld` harness or local Club Mode container smoke gate)

## Local checks

Run formatting, lints, workspace tests, and repository guards before opening a pull request:

```bash
cargo fmt --all --check
cargo clippy --all-targets --workspace --locked -- -D warnings
cargo test --workspace --locked
```

On Linux or Git Bash, you can also run the combined verification script:

```bash
bash scripts/verify.sh
```

To verify the static site (`site/`):

```bash
cd site
npm ci --no-fund --no-audit
npm run build
```

## Project invariants

- **Testnet only:** Never introduce Mainnet or Devnet endpoints (`scripts/check-testnet-only.sh`). All ledger connections must enforce `network_id = 1` (XRPL Testnet) or the local stand-alone harness (`21337`).
- **No real-money framing:** Keep player-facing copy free of real-currency framing (`scripts/check-copy.sh`).
- **Seat/host boundaries:** `league-error`, `league-seat-types`, and `league-seat-ui` must stay `#![no_std]` and free of `league-core` dependencies (checked in CI).
- **No unsafe code:** `[workspace.lints.rust]` sets `unsafe_code = "forbid"`.
- **Atlas map:** If you add or reorganize files across repository boundaries, regenerate `atlas/` with `npx --yes @dogfood-lab/atlas@1.28.0 map` and verify with `npx --yes @dogfood-lab/atlas@1.28.0 check`.

## Reporting security issues

Please do not open public issues for security vulnerabilities. Follow [SECURITY.md](SECURITY.md) to submit a private report.

## License

Contributions are licensed under the [MIT License](LICENSE).
