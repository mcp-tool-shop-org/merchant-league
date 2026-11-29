# Vendored: vrf-r255 0.1.0, patched for curve25519-dalek 5.1.0

This folder is **vrf-r255 0.1.0 as published on crates.io**, with one minimal compatibility patch so the workspace upgrades cleanly to `curve25519-dalek 5.1.0` (`RUSTSEC-2026-0620`). The workspace uses it through `[patch.crates-io]` in the root `Cargo.toml`.

## Where it comes from

- **Base:** the published crate `vrf-r255` 0.1.0. Its crates.io SHA-256 checksum is `ec2e7c083cc7b8fc3f6a4bc68f92af0e4ec0ec83b2d8a912eeced0aafa7a8379`.
- **Upstream commit:** `bd54602da7a099789fb5052678d9575c80306e8e` of https://github.com/str4d/vrf-r255.
- **Licence:** dual-licensed `MIT OR Apache-2.0`. Verbatim `LICENSE-MIT` and `LICENSE-APACHE` from the published crate are retained in this folder.
- **Files:** `Cargo.toml`, `Cargo.toml.orig`, `LICENSE-APACHE`, `LICENSE-MIT`, `README.md`, and `src/lib.rs` are copied from the published crate. `.cargo-ok`, `.cargo_vcs_info.json`, `.github/`, `.gitignore`, `rust-toolchain.toml`, and `benches/` are omitted.

## Why

On 2026-11-29, `RUSTSEC-2026-0620` (*Scalar Multiplication Arithmetic Bug in AVX-512 Backend*, affecting `curve25519-dalek` `1.1.0–5.0.0`, patched in `>= 5.1.0`) was published. Although Merchant League builds on stable Rust `1.100.0` (so the nightly-only `4.0.0–4.1.3` AVX-512 path is not compiled), the repository rule is that advisories are fixed by upgrading rather than ignored (`cargo audit --deny warnings`, no `--ignore`). `vrf-r255 0.1.0` is the latest release on crates.io (2024-03-26) and pins `curve25519-dalek = "4"`.

## The change

1. **`Cargo.toml` and `Cargo.toml.orig`:**
   - Bump `curve25519-dalek` from `"4"` (with `features = ["rand_core"]`) to `"5.1.0"` (default features only) and raise `rust-version` to `"1.85"` to match `curve25519-dalek 5.1.0`.
   - Remove the unused `criterion` benchmark target (`[[bench]]` and `[dev-dependencies.criterion]`) because `benches/` is omitted, and strip the raw personal email suffix from `authors` (`["Jack Grigg"]`, retaining full author credit alongside verbatim `LICENSE-MIT` and `LICENSE-APACHE`) so repository-wide archive scans stay clean.
2. **`src/lib.rs` (`SecretKey::generate`):**
   - Replace `Scalar::random(&mut rng)` (which moved to `rand_core 0.10` in `curve25519-dalek 5.x`) with its exact 3-line implementation from `curve25519-dalek 4.1.3` (`src/scalar.rs:597-600`): draw 64 bytes via `rng.fill_bytes(&mut scalar_bytes)` and reduce via `Scalar::from_bytes_mod_order_wide(&scalar_bytes)`.
   - This keeps `SecretKey::generate<R: RngCore + CryptoRng>` on `rand_core 0.6` and produces bit-for-bit identical secret keys, public keys, proofs, and VRF hashes for every `ChaCha20Rng` seed in `league-core`, while passing the upstream `c2sp.org/vrf-r255` test vector (`cargo test --manifest-path vendor/vrf-r255/Cargo.toml`).

## Updating

When an upstream `vrf-r255` release supports `curve25519-dalek >= 5.1.0`, delete this folder, drop the `[patch.crates-io]` `vrf-r255` entry from root `Cargo.toml`, and pin that release.
