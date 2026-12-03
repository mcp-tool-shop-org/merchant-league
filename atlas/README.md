# merchant-league: how it works

Mapped at 2026-12-03 from commit 967cc1c by Atlas 1.27.0.

## What this is

Merchant League: a slow-turn trading game for 2 to 6 players, played only on the XRPL Testnet. (written by a person)

20 parts, mostly Rust (448 files), shell (7), JavaScript (5), Python (3), CSS (2), TypeScript (2) and Astro (1). Work enters through 12 doors; the busiest is CI, which reaches 15 parts. It deploys a site to GitHub Pages. People run league-eval, league-relay, league-scorer, league-steward and league-tui. xrpl is a command built from vendor/xrpl-rust (nothing ships it).

## What changed since 2026-11-30 (0c44d91)

- league-steward now imports league-core.
- league-steward now imports league-error.
- league-steward now imports league-ledger.
- And 4 more new imports between parts.
- deploy is a new part, drawn from `deploy/**`.
- league-steward is a new part, drawn from `crates/league-steward/**`.
- the site is a new part, drawn from `site/**`.
- And 1 more change to the parts.
- 413 files given a part and 32 changed content, across 10 parts.

## What comes in

1. **CI.** On a pull request; on a push to main touching 16 paths; or by hand. Runs scripts/check-audit-allowlist.mjs, scripts/check-audit-allowlist.test.mjs, scripts/check-copy.sh and 108 more; checks crates/league-eval/src/lib.rs, crates/league-eval/src/main.rs, crates/league-gen/src/lib.rs and 6 more.
2. **Deploy site to GitHub Pages.** On a push to main touching 2 paths; or by hand. Runs site/astro.config.mjs and site/src/.
3. **league-steward** (a command people run). Runs crates/league-steward/src/bin/league-steward.rs.
4. **testnet_qualification_drills** (a command people run with `cargo run --example testnet_qualification_drills`). Runs crates/league-steward/examples/testnet_qualification_drills.rs.
5. **league-tui** (a command people run). Runs crates/league-tui/src/main.rs.
6. **league-eval** (a command people run). Runs crates/league-eval/src/main.rs.
7. **league-relay** (a command people run). Runs crates/league-relay/src/main.rs.
8. **league-scorer** (a command people run). Runs crates/league-scorer/src/main.rs.
9. **testnet_escrow_expiry** (a command people run with `cargo run --example testnet_escrow_expiry`). Runs crates/league-ledger/examples/testnet_escrow_expiry.rs.
10. **testnet_proof** (a command people run with `cargo run --example testnet_proof`). Runs crates/league-ledger/examples/testnet_proof.rs.
11. **testnet_requireauth** (a command people run with `cargo run --example testnet_requireauth`). Runs crates/league-ledger/examples/testnet_requireauth.rs.
12. **xrpl** (a command built from vendor/xrpl-rust, which nothing ships). Runs vendor/xrpl-rust/src/bin/xrpl.rs.

## What happens through CI

1. The workflow runs 6 files in scripts, 20 files in league-core, crates/league-error/ in league-error, 18 files in league-eval, 10 files in league-gen, and 55 files in 10 more parts; it checks crates/league-eval/src/lib.rs and crates/league-eval/src/main.rs in league-eval, crates/league-gen/src/lib.rs in league-gen, crates/league-relay/src/lib.rs and crates/league-relay/src/main.rs in league-relay, crates/league-scorer/src/lib.rs and crates/league-scorer/src/main.rs in league-scorer, and crates/league-steward/src/bin/league-steward.rs and crates/league-steward/src/lib.rs in league-steward.
2. It writes to site/audit-report.json, which is not tracked.
3. It uploads coverage to Codecov.

## Who reads the results

CI writes only to site/audit-report.json, which is not tracked.

## The other doors

**Deploy site to GitHub Pages** runs site/astro.config.mjs and site/src/, and deploys the site on main.

**league-steward** (a command people run) runs crates/league-steward/src/bin/league-steward.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types and league-standalone.

**testnet_qualification_drills** (a command people run with `cargo run --example testnet_qualification_drills`) runs crates/league-steward/examples/testnet_qualification_drills.rs and reaches league-core, league-error, league-ledger, league-relay, league-season, league-seat-types and league-standalone.

**league-tui** (a command people run) runs crates/league-tui/src/main.rs and reaches league-core, league-error, league-gen, league-relay, league-seat-types and league-seat-ui.

**league-eval** (a command people run) runs crates/league-eval/src/main.rs and reaches league-core, league-error, league-relay, league-scorer and league-seat-types.

**league-relay** (a command people run) runs crates/league-relay/src/main.rs and reaches league-core, league-error and league-seat-types.

**league-scorer** (a command people run) runs crates/league-scorer/src/main.rs and reaches league-core, league-error and league-seat-types.

**testnet_escrow_expiry** (a command people run with `cargo run --example testnet_escrow_expiry`) runs crates/league-ledger/examples/testnet_escrow_expiry.rs and reaches league-error.

**testnet_proof** (a command people run with `cargo run --example testnet_proof`) runs crates/league-ledger/examples/testnet_proof.rs and reaches league-error.

**testnet_requireauth** (a command people run with `cargo run --example testnet_requireauth`) runs crates/league-ledger/examples/testnet_requireauth.rs and reaches league-error.

**xrpl** (a command built from vendor/xrpl-rust, which nothing ships) runs vendor/xrpl-rust/src/bin/xrpl.rs.

## What breaks what

- **league-seat-types** is imported by 8 parts (league-core, league-eval, league-gen, league-relay, league-scorer, league-seat-ui, league-steward, league-tui) and sits on the path of 7 doors.
- **league-core** is imported by 7 parts (league-eval, league-gen, league-relay, league-scorer, league-standalone, league-steward, league-tui) and sits on the path of 7 doors.
- **league-error** is imported by 6 parts (league-core, league-ledger, league-relay, league-seat-types, league-standalone, league-steward) and sits on the path of 10 doors.
- **league-relay** is imported by 3 parts (league-eval, league-steward, league-tui) and sits on the path of 6 doors.
- **league-ledger** is imported by 2 parts (league-standalone, league-steward) and sits on the path of 6 doors.
- **league-scorer** is imported by 1 part (league-eval) and sits on the path of 3 doors.
- **league-season** is imported by 1 part (league-steward) and sits on the path of 3 doors.
- **league-standalone** is imported by 1 part (league-steward) and sits on the path of 3 doors.

## What tends to change together

- **crates/league-eval/src/cli.rs** and **crates/league-eval/src/lib.rs** changed together in 7 of 7 commits, inside the league-eval part.
- **crates/league-eval/src/driver.rs** and **crates/league-eval/tests/play_and_branch.rs** changed together in 7 of 7 commits, inside the league-eval part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/composer.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/lib.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.
- **crates/league-seat-types/src/view.rs** and **crates/league-seat-ui/src/render.rs** changed together in 6 of 6 commits, and the league-seat-ui part imports the league-seat-types part.

Confidence is low: fewer than 25 source files reach 10 revisions in the window.

Window: 180 days; a pair counts from 3 shared commits, since 14 source files reach 10 revisions; the floor rises to 10 when 25 do.

## What no test touches

Every code part is touched by at least one test.

league-seat-ui is tested only by the unit tests in its own files.

league-tui is tested only by the unit tests in its own files.

## Written but never read

No place is written by the files this map could read, so none goes unread; 1 file could not be.

## Helpers that look duplicated

No two parts export a helper that looks alike in the files this map could read; 1 file could not be.

## Generated, never hand-edited

Nothing in the files this map could read writes to a tracked place; 1 file could not be.

## Hand-authored

People write .github/, deploy/, docs/, the repository root and site/; 79 writes with paths built at run time may land here.

## Where to start

crates/league-steward/src/bin/league-steward.rs → crates/league-steward/src/lib.rs → crates/league-steward/src/daemon.rs → crates/league-core/src/lib.rs → crates/league-core/src/bot.rs → crates/league-core/src/commit.rs → crates/league-seat-types/src/lib.rs → crates/league-error/src/lib.rs

Read those in order to follow one run of league-steward end to end. This path follows league-steward (a command people run) from its entry, since CI runs only tests, scripts that import no code here and checks.

## What this map cannot see

- 55 imports could not be resolved: `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::Client`; `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::framer_async::Framer`; `vendor/xrpl-rust/src/asynch/clients/websocket/_no_std.rs` imports `embedded_websocket_embedded_io::framer_async::ReadResult`; and 52 more.
- 1 file uses syntax the parser cannot read (crates/league-ledger/tests/vectors/LICENSE-xrpl.js), so what it imports is not known.
- 79 writes and 80 reads use paths built at run time and are not named here.
- 1 write goes to places this repository does not track, so it is not listed as generated.
- 32 writes and 100 reads go to a path their caller passes, not to this repository.
- 3 writes and 1 read go to a temporary directory, not to this repository.
- 4 commands are built at run time and not followed.
- There is a Dockerfile that no workflow runs; what deploys from it does so from outside this repository, and is not on this page.
- Statistics confidence is low: fewer than 25 source files reach 10 revisions in the window.

Regenerate with `npx --yes @dogfood-lab/atlas map`.
