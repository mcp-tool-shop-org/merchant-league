# Vendored: xrpl-rust 1.3.0, patched

This folder is **xrpl-rust 1.3.0 as published on crates.io**, with six changes on top. The workspace uses it through `[patch.crates-io]` in the root `Cargo.toml`.

## Where it comes from

- **Base:** the published crate `xrpl-rust` 1.3.0. Its SHA-256 is `c0c758f6900c150c4b4bd9ebef6f403717bdf23d047a2c3bf0da15dd8be4aae9`, matching crates.io's checksum.
- **Same as the tag:** its `src/` is identical (ignoring line endings) to the upstream tag `v1.3.0`, `2f2deb9f7daab682b6816458fcbece6c3bbe0fa6`, of https://github.com/XRPLF/xrpl-rust.
- **Licence:** ISC. `LICENSE` is the repository's, copied from the tag, because the published crate doesn't include it. Its notice must stay in every copy.
- **Files:** `Cargo.toml` (the published, normalised manifest), `Cargo.toml.orig`, `README.md` and `src/` are from the published crate. Its `Cargo.lock`, `.cargo-ok` and `.cargo_vcs_info.json` are left out. (The crate's `Cargo.lock` was committed by mistake at first and removed after Carbon's review on 2026-11-14. It pinned crypto-bigint 0.5.5 and atomic-polyfill 1.0.3, and Cargo never read it, since only the workspace's root lock counts.)

## Why

xrpl-rust 1.3.0 depends directly on crypto-bigint 0.5, which has an advisory with no fix in 0.5: RUSTSEC-2026-0387, timing variability in operations meant to be constant-time. Upstream fixed this after 1.3.0, but no release carries the fix yet. The repository's rule is that advisories are fixed, never ignored (Director, 2026-11-14), so the fix is applied here. It also depended on chrono 0.4, marked unmaintained in RUSTSEC-2026-0543. Merchant League also needs two transaction features 1.3.0 doesn't have.

## The changes

1. **Upstream's own fix for RUSTSEC-2026-0387**, from XRPLF/xrpl-rust `2a5191b1442d2a77c9a89ae860f71b319ef693f2` (#376, 2026-10-26). Only two of its files are taken:
   - `Cargo.toml` (and `Cargo.toml.orig`): the `crypto-bigint` dependency is removed.
   - `src/core/keypairs/algorithms.rs`: secp256k1 secret-key validation goes through libsecp256k1 (`SecretKey::from_byte_array`), in constant time. This also fixes an off-by-one: the old check accepted a key equal to the curve order. Upstream's test for it is included.

   Not taken: the commit's `.cargo/audit.toml`, CI workflow and CHANGELOG edits. Both files were identical at the tag and at the fix's parent (`4d579ffe66`), so the change applied cleanly.
2. **TokenEscrow:** `EscrowCreate.amount` is a full `Amount`, XRP or a fungible token, where it was `XRPAmount` only. `EscrowCreate::new` takes `impl Into<Amount>`, so code passing an `XRPAmount` keeps compiling. Tests: a token escrow's JSON round trip, an MPT escrow's, and the constructor still taking drops.
   - **Expiry rules, as rippled checks them** (`EscrowCreate::preflight`, rippled 3.4.1), the same for XRP and tokens:
     - `FinishAfter` or `CancelAfter` is required;
     - without `FinishAfter`, a `Condition` is required;
     - `CancelAfter` must be after `FinishAfter` (already checked by upstream).

     Measured on the Testnet in `docs/receipts/design-check-escrow-expiry-2026-11-14/`.
   - **The condition, as rippled decodes it** (`Condition::deserialize`, rippled 3.4.1):
     - a DER PREIMAGE-SHA-256 condition, at most 128 bytes, with nothing after it;
     - a 32-byte fingerprint;
     - a cost of 1 to 5 bytes, at most 128;
     - the other condition types are refused, as rippled refuses them.

     An empty or malformed condition is refused before signing.
     Long-form DER lengths are read as 64-bit values (up to 8 length bytes), so the check gives 64-bit rippled's answer on any build target, 32-bit and wasm included. That was checked on wasm32 under Node's WASI.

     This decoder is a port of rippled's: XRPLF/rippled, tag 3.4.1, commit `00e640751460c137636fdb6dae6b4280de355d81`, from Condition.cpp and conditions/detail/utils.h. rippled is ISC.
     - Its notice is in `LICENSE-rippled`: rippled's `LICENSE.md` at that tag, copied verbatim, sha256 `4c697169c3dd8c4ff3c88bede09ed9cc0490ea41e5c0c460ea17d15e357f2c8c`.
     - The ported code carries a header naming the source.
3. **DomainID (Permissioned DEX):** an optional `domain_id` on `OfferCreate` and `Payment`, serialised as `DomainID` and set with `with_domain_id`. It's validated by `PermissionedDomainSet`'s own `validate_domain_id`: 64 hex digits in either case, not all zero. The binary codec's definitions already had the field (Hash256, number 34). Tests: JSON round trip, validation, and omission when unset.
4. **Drop `chrono` (`RUSTSEC-2026-0543`, "chrono is unmaintained"):**
   - `src/utils/time_conversion.rs` and its `pub mod` / `pub use` lines in `src/utils/mod.rs` are deleted. That module was the crate's only `chrono` user, and its two public functions (`posix_to_ripple_time` and `ripple_time_to_posix`) had no callers in `vendor/` or `crates/`; the deleted module also exported the constants `RIPPLE_EPOCH` and `MAX_XRPL_TIME` and the two `pub(crate)` functions `ripple_time_to_datetime` and `datetime_to_ripple_time`, none of them used outside it.
   - `[dependencies.chrono]` and `"chrono/std"` are removed from `Cargo.toml` and `Cargo.toml.orig`.
   - `serde_with` is set to `default-features = false` and `features = ["macros"]` in both manifests: `xrpl-rust` uses only `serde_with::skip_serializing_none`, while `serde_with`'s default `std` and `alloc` features carry weak `chrono_0_4?/...` references that otherwise keep `chrono` in `Cargo.lock`.
   - Upstream's `README.md` (lines 756–772 of the vendored copy) still shows the removed functions and is left untouched.
5. **Drop `heapless` 0.8.0 (nine `unsound` advisories, `RUSTSEC-2026-0574` to `RUSTSEC-2026-0582`, all fixed in `heapless` 0.9.4):**
   - `heapless` 0.8.0 reached `Cargo.lock` two ways, both through this crate: `embassy-sync` 0.6.2 (a required dependency), and `embedded-websocket-embedded-io` 0.1.0, an optional dependency meant for the `websocket` feature, which the league never enables. It was locked anyway because the `std` feature, which the league does enable, listed `"embedded-websocket-embedded-io/std"`, and a `dep/feature` entry turns the optional dependency on. `cargo audit` reads `Cargo.lock`, so leaving `websocket` off was not enough. Measured on this change: with the dependency kept and that `std` line removed, it leaves `Cargo.lock`; with the weak form `"embedded-websocket-embedded-io?/std"` it stays in `Cargo.lock` (Cargo resolves the lockfile without regard to the `?`), so the weak form was not a fix.
   - `embassy-sync` goes from `0.6.0` to `0.8.0` in `Cargo.toml` and `Cargo.toml.orig`. 0.8.0 requires `heapless` `^0.9`; 0.6.2 and 0.7.2 require `^0.8`, so a `[patch]` could not move them.
   - The `"embedded-websocket-embedded-io/std"` line and the `embedded-websocket-embedded-io` dependency itself are removed from both manifests (removing the line alone would have been enough to clear the audit; the dependency goes too, so that nothing can bring `heapless` 0.8.0 back), and `"websocket"` is removed from the `default` feature list in both. The `websocket` feature name stays defined, without that dependency, so the `cfg(feature = "websocket")` lines in `src/` are still known to the compiler. **The vendored crate's `websocket` feature no longer builds.** Nothing in the league uses it.
   - `src/` is untouched. Outside the `websocket` module, this crate uses `embassy-sync` only for `Mutex` and the raw mutex types (`src/asynch/clients/` and `src/clients/`); `Channel` is used only in `src/asynch/clients/websocket/`.
6. **Upgrade `ed25519-dalek` `2.1.1` -> `3.0.0` (`RUSTSEC-2026-0620`, `curve25519-dalek` AVX-512 scalar multiplication bug, patched in `curve25519-dalek >= 5.1.0`):**
   - `ed25519-dalek` is bumped from `"2.1.1"` to `"3.0.0"` (`default-features = false`, `features = ["alloc", "zeroize"]`) in both `Cargo.toml` and `Cargo.toml.orig` so `Cargo.lock` resolves solely to `curve25519-dalek 5.1.0` with zero remaining `curve25519-dalek 4.x` entries.
   - `src/core/keypairs/algorithms.rs`: switch `use ed25519_dalek::ed25519::signature::SignerMut;` to `use ed25519_dalek::Signer;` (matching `signature 3.0.0`) and drop unnecessary `mut` on `signing_key` in `Ed25519::sign`.

Upstream main (`b345290`, 2026-11-14) has neither the TokenEscrow nor the DomainID change. Offering them upstream is approved, after a Carbon review, and the Director is told before the PR opens.

## The build uses

`default-features = false` with `std`, `core`, `utils`, `models` and `wallet`, and `serde_with` is built with `macros` only (`default-features = false`). The `json-rpc` feature (reqwless, embedded-tls) is **off**: it would bring crypto-bigint 0.5 back through p256 0.13, plus atomic-polyfill (RUSTSEC-2023-0089). Submission goes through the league's own JSON-RPC client instead.

**Mainnet:** the library's only Mainnet hosts (`DEFAULT_MAINNET_URL` and `DEFAULT_WEBSOCKET_URL`, both xrplcluster.com) are in `src/cli/`. That module is compiled only with the `cli` feature (`src/lib.rs:40`), which the league leaves off, so they're not in the game's build. The league's guard still refuses any server that doesn't report the Testnet's network id.

**Formatting:** `escrow_create.rs`, `offer_create.rs` and `payment.rs` are formatted with rustfmt (edition 2021, no config), as upstream's own files are. The pass touched only layout, and it reformatted the TokenEscrow and DomainID lines added before it.

## Checks at vendoring

- `cargo tree -i crypto-bigint`: no such package in the lock.
- `grep -c '^name = "chrono"$' Cargo.lock`: `0`.
- `cargo tree -i chrono --target all`: ``error: package ID specification `chrono` did not match any packages``.
- `cargo audit --deny warnings`: clean (407 crate dependencies scanned), with no ignores and no `audit.toml`.
- The vendored crate's own tests: 1,283 pass at initial vendoring with these features, including the new ones; change 4 deleted `src/utils/time_conversion.rs` and its 11 tests with it (the vendored suite is not re-run).

## Live proof

Both new features were proved on the XRPL Testnet on 2026-11-14 (`docs/receipts/m2c-patched-xrpl-rust-proof-2026-11-14/`):

- **Token escrow.** It was refused (`tecNO_PERMISSION`) until the issuer set Allow Trust Line Locking, then created and finished.
- **Expiry.** A token escrow with a condition and no expiry was refused with `temBAD_EXPIRATION`.
  - This was first written up as "token escrows need `CancelAfter`", which was wrong.
  - rippled's rule is general: `FinishAfter` or `CancelAfter`, and a `Condition` without `FinishAfter`.
  - A token escrow with only `FinishAfter` was accepted live.
  - The model now checks the general rule.
- **DomainID.** Domain offers were accepted for credentialed accounts and refused for an outsider. An open-book offer did not cross a domain offer.

The validated transactions are test vectors in `crates/league-ledger/tests/vectors/`.

## Known, not patched

- `Credential` (used by `PermissionedDomainSet`) deserialises only from borrowed text, not from a `serde_json::Value`. The league builds that transaction with its constructor. This is a candidate for the upstream offer.

## Updating

When an xrpl-rust release carries the fix and these two features and also builds without chrono, drop this folder and the `[patch.crates-io]` entry, and pin that release. Until then, any change here is reviewed like the league's own code.
