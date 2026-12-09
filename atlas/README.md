# merchant-league: how it works

Mapped at 2026-12-09 from commit 7b4732b by Atlas 1.28.0.

## What this is

Merchant League: a slow-turn trading game for 2 to 6 players, played only on the XRPL Testnet. (written by a person)

21 parts, mostly Rust (452 files), shell (7), JavaScript (5), Python (3), Astro (2), CSS (2) and TypeScript (2). Work enters through 17 doors; the busiest is CI, which reaches 15 parts. It deploys a site to GitHub Pages. People run league-eval, league-relay, league-scorer, league-steward and league-tui. market_action_and_bundle, replay_and_protocol, steward_firewall_and_scrubber and xrpl are commands built from fuzz and vendor/xrpl-rust (nothing ships them).

## What changed since 2026-12-07 (3186449)

- fuzz now imports league-core.
- fuzz now imports league-error.
- fuzz now imports league-seat-types.
- And 1 more new import between parts.
- CodeQL (.github/workflows/codeql.yml) is a new door. It starts on a pull request to main; on a push to main; on a schedule (`23 6 * * 1`), Monday at 06:23 UTC; or by hand. It runs no file this map can see.
- OpenSSF Scorecard (.github/workflows/scorecard.yml) is a new door. It starts on a `branch_protection_rule` event; on a schedule (`13 17 * * 5`), Friday at 17:13 UTC; or by hand. It runs no file this map can see.
- market_action_and_bundle (fuzz/Cargo.toml) is a new command. It runs fuzz/fuzz_targets/market_action_and_bundle.rs.
- And 2 more changes to doors.
- crates/league-core/ is now also read by fuzz/Cargo.toml.
- crates/league-error/ is now also read by fuzz/Cargo.toml.
- crates/league-seat-types/ is now also read by fuzz/Cargo.toml.
- And 6 more new writers and readers of places.
- fuzz is a new part, drawn from `fuzz/**`.
- 10 files added and 6 changed content, across 3 parts.

## What comes in

1. **CI.** On a pull request; on a push to main touching 18 paths; or by hand. Runs scripts/check-audit-allowlist.mjs, scripts/check-audit-allowlist.test.mjs, scripts/check-copy.sh and 118 more; checks crates/league-eval/src/lib.rs, crates/league-eval/src/main.rs, crates/league-gen/src/lib.rs and 6 more.
2. **Deploy site to GitHub Pages.** On a push to main touching 2 paths; or by hand. Runs site/astro.config.mjs and site/src/.
3. **CodeQL.** On a pull request to main; on a push to main; on a schedule (`23 6 * * 1`), Monday at 06:23 UTC; or by hand. Runs no file this map can see.
4. **OpenSSF Scorecard.** On a `branch_protection_rule` event; on a schedule (`13 17 * * 5`), Friday at 17:13 UTC; or by hand. Runs no file this map can see.
5. **replay_and_protocol** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/replay_and_protocol.rs.
6. **steward_firewall_and_scrubber** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/steward_firewall_and_scrubber.rs.
7. **league-steward** (a command people run). Runs crates/league-steward/src/bin/league-steward.rs.
8. **testnet_qualification_drills** (a command people run with `cargo run --example testnet_qualification_drills`). Runs crates/league-steward/examples/testnet_qualification_drills.rs.
9. **league-tui** (a command people run). Runs crates/league-tui/src/main.rs.
10. **league-eval** (a command people run). Runs crates/league-eval/src/main.rs.
11. **league-relay** (a command people run). Runs crates/league-relay/src/main.rs.
12. **league-scorer** (a command people run). Runs crates/league-scorer/src/main.rs.
13. **market_action_and_bundle** (a command built from fuzz, which nothing ships). Runs fuzz/fuzz_targets/market_action_and_bundle.rs.
14. **testnet_escrow_expiry** (a command people run with `cargo run --example testnet_escrow_expiry`). Runs crates/league-ledger/examples/testnet_escrow_expiry.rs.
15. **testnet_proof** (a command people run with `cargo run --example testnet_proof`). Runs crates/league-ledger/examples/testnet_proof.rs.
16. **testnet_requireauth** (a command people run with `cargo run --example testnet_requireauth`). Runs crates/league-ledger/examples/testnet_requireauth.rs.
17. **xrpl** (a command built from vendor/xrpl-rust, which nothing ships). Runs vendor/xrpl-rust/src/bin/xrpl.rs.

## What happens through CI

1. The workflow runs 6 files in scripts, 21 files in league-core, crates/league-error/ in league-error, 21 files in league-eval, 10 files in league-gen, and 61 files in 10 more parts; it checks crates/league-eval/src/lib.rs and crates/league-eval/src/main.rs in league-eval, crates/league-gen/src/lib.rs in league-gen, crates/league-relay/src/lib.rs and crates/league-relay/src/main.rs in league-relay, crates/league-scorer/src/lib.rs and crates/league-scorer/src/main.rs in league-scorer, and crates/league-steward/src/bin/league-steward.rs and crates/league-steward/src/lib.rs in league-steward.
2. It writes to site/audit-report.json, which is not tracked.
3. It uploads coverage to Codecov.

## Who reads the results

CI writes only to site/audit-report.json, which is not tracked.

## The other doors

**Deploy site to GitHub Pages** runs site/astro.config.mjs and site/src/, and deploys the site on main.

**CodeQL** runs no file this map can see and scans code with CodeQL.

**OpenSSF Scorecard** runs no file this map can see and uploads a SARIF report to code scanning.

**replay_and_protocol** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/replay_and_protocol.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types, league-standalone and league-steward.

**steward_firewall_and_scrubber** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/steward_firewall_and_scrubber.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types, league-standalone and league-steward.

**league-steward** (a command people run) runs crates/league-steward/src/bin/league-steward.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types and league-standalone.

**testnet_qualification_drills** (a command people run with `cargo run --example testnet_qualification_drills`) runs crates/league-steward/examples/testnet_qualification_drills.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types and league-standalone.

**league-tui** (a command people run) runs crates/league-tui/src/main.rs and reaches league-core, league-error, league-gen, league-relay, league-seat-types and league-seat-ui.

**league-eval** (a command people run) runs crates/league-eval/src/main.rs and reaches league-core, league-error, league-relay, league-scorer and league-seat-types.

**league-relay** (a command people run) runs crates/league-relay/src/main.rs and reaches league-core, league-error and league-seat-types.

**league-scorer** (a command people run) runs crates/league-scorer/src/main.rs and reaches league-core, league-error and league-seat-types.

**market_action_and_bundle** (a command built from fuzz, which nothing ships) runs fuzz/fuzz_targets/market_action_and_bundle.rs and reaches league-error and league-seat-types.

**testnet_escrow_expiry** (a command people run with `cargo run --example testnet_escrow_expiry`) runs crates/league-ledger/examples/testnet_escrow_expiry.rs and reaches league-error.

**testnet_proof** (a command people run with `cargo run --example testnet_proof`) runs crates/league-ledger/examples/testnet_proof.rs and reaches league-error.

**testnet_requireauth** (a command people run with `cargo run --example testnet_requireauth`) runs crates/league-ledger/examples/testnet_requireauth.rs and reaches league-error.

**xrpl** (a command built from vendor/xrpl-rust, which nothing ships) runs vendor/xrpl-rust/src/bin/xrpl.rs.

## What breaks what

- **league-seat-types** is imported by 9 parts (fuzz, league-core, league-eval, league-gen, league-relay, league-scorer, league-seat-ui, league-steward, league-tui) and sits on the path of 10 doors.
- **league-core** is imported by 8 parts (fuzz, league-eval, league-gen, league-relay, league-scorer, league-standalone, league-steward, league-tui) and sits on the path of 9 doors.
- **league-error** is imported by 7 parts (fuzz, league-core, league-ledger, league-relay, league-seat-types, league-standalone, league-steward) and sits on the path of 13 doors.
- **league-relay** is imported by 3 parts (league-eval, league-steward, league-tui) and sits on the path of 8 doors.
- **league-ledger** is imported by 2 parts (league-standalone, league-steward) and sits on the path of 8 doors.
- **league-season** is imported by 1 part (league-steward) and sits on the path of 5 doors.
- **league-standalone** is imported by 1 part (league-steward) and sits on the path of 5 doors.
- **league-steward** is imported by 1 part (fuzz) and sits on the path of 5 doors.

## What tends to change together

- **crates/league-eval/src/driver.rs** and **crates/league-eval/tests/play_and_branch.rs** changed together in 8 of 8 commits, inside the league-eval part.
- **crates/league-eval/src/cli.rs** and **crates/league-eval/src/lib.rs** changed together in 7 of 7 commits, inside the league-eval part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/composer.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/lib.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/render.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.

Confidence is low: fewer than 20 source files reach 10 revisions in the window.

Window: 180 days; a pair counts from 3 shared commits, since 14 source files reach 10 revisions; the floor rises to 10 when 25 do.

## What no test touches

- **fuzz** is imported by no test.

league-seat-ui is tested only by the unit tests in its own files.

league-tui is tested only by the unit tests in its own files.

## Written but never read

No place is written by the files this map could read, so none goes unread; 1 file could not be.

## Helpers that look duplicated

No two parts export a helper that looks alike in the files this map could read; 1 file could not be.

## Generated, never hand-edited

Nothing in the files this map could read writes to a tracked place; 1 file could not be.

## Hand-authored

People write .github/, deploy/, docs/, the repository root and site/; 68 writes with paths built at run time may land here.

## Where to start

fuzz/fuzz_targets/replay_and_protocol.rs → crates/league-steward/src/lib.rs → crates/league-standalone/src/client.rs → crates/league-ledger/src/client.rs → crates/league-ledger/src/lib.rs → crates/league-error/src/lib.rs

Read those in order to follow one run of replay_and_protocol end to end. This path follows replay_and_protocol (a command built from fuzz, which nothing ships) from its entry, since CI runs only tests, scripts that import no code here and checks.

## What this map cannot see

- 55 imports could not be resolved: `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::Client`; `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::framer_async::Framer`; `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::framer_async::ReadResult`; and 52 more.
- 1 file uses syntax the parser cannot read (crates/league-ledger/tests/vectors/LICENSE-xrpl.js), so what it imports is not known.
- 68 writes and 81 reads use paths built at run time and are not named here.
- 1 write goes to places this repository does not track, so it is not listed as generated.
- 33 writes and 113 reads go to a path their caller passes, not to this repository.
- 3 writes and 1 read go to a temporary directory, not to this repository.
- 4 commands are built at run time and not followed.
- There is a Dockerfile that no workflow runs; what deploys from it does so from outside this repository, and is not on this page.
- Statistics confidence is low: fewer than 20 source files reach 10 revisions in the window.

Regenerate with `npx --yes @dogfood-lab/atlas map`.
