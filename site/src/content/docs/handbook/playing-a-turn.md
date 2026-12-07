---
title: Playing a season
description: Complete guide to playing offline hot-seat Club Mode and remote Game Mode in league-tui — Lobby setup, --join, .league/ session keys, the four zones, Diplomatic Desk, Ledger Proof drawer, Privacy Curtains, save/resume, and replay/transcript export.
sidebar:
  order: 6
---

:::caution[Prototype · source only]
Offline **Club Mode** in `league-tui` is playable from source across a full 24–32 turn season (keeping `4: Diplomatic Desk (Disabled)` disabled in offline hot-seat mode). In remote **Game Mode** (`league-tui --join <https://... or loopback url> --seat <0..=5> --save-dir <dir>`), Tab `4: Diplomatic Desk` is active with Ed25519-signed reads, typed `IntentHeader` whispers, the `[Verified on XRPL Ledger #...]` drawer, `SeasonMode`/`LiveClub` presets, and opt-in scrubbed transcript export (`t` on End-of-Season Tab 4). Live VPS Playtest 1 hosting comes next, and no container image is published yet.
:::

## Launching and setting up a table (Lobby)

Start an offline hot-seat season from source with a save directory so progress checkpoints automatically:

```bash
cargo run -p league-tui --locked -- --save-dir ./saves
```

Use `Up`/`Down` (or `Tab`/`BackTab`) in the **Club Mode Lobby** to configure your table before pressing `Enter` on **Start Club Mode Table**:

- **Seat Count (`4–6`):** Step between `4`, `5`, and `6` seats (`Left`/`Right` or `+`/`-`).
- **Seats (`Human` vs `ClubBot`):** Press `Space`, `Left`, or `Right` on any seat row to toggle between local `Human` (default Standing Regent fallback doctrine active) and deterministic rules-only `ClubBot`. At least one seat must be `Human`.
- **Layout Seed (Dev pool, `0..=9999`):** Type decimal digits directly (`Backspace` deletes). Reserved test and evaluation seeds are refused (`RESERVED_SEED_FORBIDDEN` / `SEED_POOL_MISMATCH`) so benchmark tables stay isolated.
- **Turn Clock (`180–300 s`, `210 s` default, or `Untimed`):** `Left`/`Right` steps by `15 s`, and `Space` toggles `Untimed`. Each turn's **Talk & Market** phase splits into two passes (see [The game](/merchant-league/handbook/the-game/)): **Sub-Pass A (`[OPEN BOOK]`)**, where seats negotiate and both post and cancel open market offers, and **Sub-Pass B (`[CANCEL LOCKED]`)**, where open offers lock against cancellation so quotes cannot be pulled at the last instant while seats finalize their sealed orders before the turn sweeps. Timed turns divide budget `B` across `H` human seats: each human receives `floor(0.75 * B / H)` seconds in Sub-Pass A and `floor(0.25 * B / H)` seconds in Sub-Pass B (`157 s / 52 s` at `H = 1`, `B = 210 s`).
- **Curtain PINs (`Enabled` / `Disabled`):** Toggle optional 4-digit table-local Curtain PINs (`Space`/`Left`/`Right`). Never pass PIN digits on the command line; when enabled, each human seat sets its own PIN behind the Privacy Curtain at its first turn.
- **CLI overrides win:** Passing `--turn-clock <180..=300>`, `--untimed`, or `--pins` on the CLI overrides any conflicting Lobby or resumed `.seal` option (displayed inline on the Lobby row).

Every valid Lobby start opens Seat `0`'s initial **Privacy Curtain** cleanly with zero `SeatObservation`s built beforehand. If an unfinished `club-*.seal` file already exists in `--save-dir`, Lobby refuses to start with `UNFINISHED_SEASON_EXISTS` so active progress cannot be overwritten; once a completed season's replay is exported (wiping its `.seal`), starting a new season selects the next free table ID (`club-2`, …).

## Four-zone workspace

Once the Curtain lifts for an active human seat, the turn renders inside a responsive four-zone layout built strictly from that seat's `SeatObservation`:

- At **`100×30` or larger**, the screen shows the Header Bar on top, three side-by-side panels (`Public Table & Ledger Mirror`, `Action & Order Composer`, and `Private Vault & Diagnostics`) across the middle, and a two-row Status Line (refusal alert row above shortcuts) along the bottom.
- At **`80×24`**, the four zones stack vertically so every row is either shown at full height or reachable via that zone's scroll (`Up`/`Down`/`PageUp`/`PageDown`); non-table lines wider than a zone's inner width clip cleanly at that zone's width.
- Below **`80×24`**, the terminal renders `"Terminal too small"` until resized.

Goods appear with both their role-qualified guild name and 3-letter ledger code (for example `Rough Timber [TMB]`, `Seasoned Timber [TMB]`, and `Clearinghouse Marks [CRED]`). Press `c` at any time to toggle between guild names and plain codes.

### Accessibility, glyphs & linear `--screen-reader` mode

- **`NO_COLOR` and `--no-color`:** Setting a non-empty `NO_COLOR` environment variable or passing `--no-color` suppresses every ANSI foreground and background palette color across all Club Mode screens (Lobby, Privacy Curtain, four-zone Turn workspace, Session Standby, and End of Season).
- **`▲` / `▼` / `=` glyphs:** Every genuinely color-coded indicator pairs with an explicit ASCII/Unicode shape marker — market lock status (`=` `[OPEN BOOK]` vs `▼` `[CANCEL LOCKED]`), Curtain state and PIN retries (`▲`/`=`/`▼`), `▼ Terminal too small`, What-If `CRED`/debt/equity trajectory deltas (`▼` when debt drops, `▲` when debt rises), resume digest `PBRS` and Regent/AI intervention badges, refusal banners (`▼ REFUSED`), and awarded vs unmet mandates — so screens remain unambiguous without color.
- **`--screen-reader`:** Renders a linear plain-text, borderless layout (zero box-drawing frames or multi-column side-by-side splits) reading top-to-bottom across Header (including `EDIT DRAFT` / `EDIT NOTES` mode tags), **Previously This Season** digest, Public Table & Ledger Mirror, Active Workspace (`[SELECTED]` marks focused controls), and Private Vault, scrolling automatically with arrow/zone selection as well as `PageUp`/`PageDown`/`Home`.

### Previously This Season resume digest

When resuming a saved season (`--resume`) with completed turns, lifting the Privacy Curtain automatically opens the **Previously This Season** digest built deterministically from public sweep receipts: turn-by-turn resource, debt, and equity deltas (`pbrs_deltas`), bilateral trade fills/partners, table-wide clearing/workshop/project/upkeep/spoilage totals, credit/governance outcomes, and up to the last three swept turns. Press `d` at any time to collapse or re-open the digest without exposing any private seat data.

## Reading the public ledger abbreviations

The compact five-column table inside **Public Table & Ledger Mirror** uses fixed abbreviations so leading digits never clip across narrow layouts (`100×30` and `120×40`), paired with full unclipped **Standing & Legend** rows scrollable directly below the table:

| Abbreviation | Meaning |
| --- | --- |
| `St` | Seat column (`S0`..`S5`) plus public status markers (`[AI]` `ClubBot`/`AiSyndicate`, `[W]` wash-frozen, `[B]` bond-breached) |
| `CRED` | Seat's public Clearinghouse Marks (`CRED`) cash balance |
| `Debt` | Seat's outstanding `cred_debt` |
| `Tr` | Public credit rating tier (`Aaa`..`D`) |
| `TarR/M` | Export tariff basis points for raw / manufactured (refined) goods (`raw_tariff_bps`/`refined_tariff_bps`) |
| `k` / `M` | Unambiguous decimal SI suffixes (`1k = 1,000`, `1M = 1,000,000`) used only when the exact integer exceeds column width |
| `+` | Trailing remainder indicator when an abbreviated `k` or `M` value is not exact (scroll to Standing & Legend for exact marks) |

## The four zones and Sweep Chronicle

1. **Header Bar:** current table ID, Turn `t`, phase, active pass (**Sub-Pass A** `[OPEN BOOK]` vs **Sub-Pass B** `[CANCEL LOCKED]`), live countdown (`Clock: MM:SS` or `Clock: Untimed`), Turn `24–32` closing hazard, active guild and `Human` / `ClubBot` role, `trade_minister` / `cartel_chair` badges, active shocks (with severity), and already-announced shock forecasts (always hiding unannounced magnitudes).
2. **Public Table & Ledger Mirror:** per-seat public table above, scrollable exact-figure Standing & Legend, free raw/refined balances, open and cartel DEX offers, open credit checks, coin escrows (`TokenEscrowVault`), dual-sided deal escrows (`DualEscrowVault`), non-binding trade pledges (`IntentPledge`), private cartel books (`CartelDomain`), council platforms (`CouncilPlatform`), and active charters (`ActiveCharter`).
3. **Action & Order Composer (`1`, `2`, `3`):**
   - **Tab 1 — Market & Contracts (`1`):** all 10 open-market actions: posting/canceling DEX offers (`PostOffer`, `CancelOffer` — blocked once `[CANCEL LOCKED]` engages in Sub-Pass B), writing/canceling credit checks (`CreateCheck`, `CancelCheck`), locking/reclaiming coin escrows (`CreateEscrow`, `CancelExpiredEscrow`), recording trade pledges (`RecordIntentPledge`), standing for council or cartel chair (`StandForOffice`), flagging suspicious wash trades (`FlagWashFreeze`), and buying emergency goods from the town (`TownImport`).
   - **Tab 2 — Workshop, Deals & Politics (`2`):** your sealed turn orders committed at the end of the turn: workshop runs, shared project deliveries, atomic swaps, bilateral contract deliveries, dual-sided escrows, debt repayment, escrow finishes, and check cashing, plus council votes on turns divisible by `4` and charter bids on turns divisible by `6`.
   - **Tab 3 — What-If Sandbox (`3` or `p`):** simulates your staged orders with selectable tie-break and counterparty assumptions, showing projected post-sweep balances, hypothetical close marks, and any refusal messages before you commit.
   - **Tab 4 — Diplomatic Desk (Disabled):** shown disabled in offline Club Mode; enabled in remote `--join` Game Mode for signed whispers.
4. **Private Vault & Diagnostics:** visible strictly while that human seat is unlocked — your Turn-1 secret objective (`PrivateMandate`), any active **Oracle Auditor** early shock hint (without magnitude until the shock lands), five health gauges (`SeatStatePredicates`: Upkeep & Debt, Spoilage & Conversion, Good Scarcity, Coalition Reach, and Season End & Marks), and personal scratch notes (`n`).

Press `r` or `F2` to open the **Sweep Chronicle** modal (the 30 seat-safe fields of `PublicSweepReceipt`, never `newly_drawn_shocks` or `post_state_digest`), `v` or `F3` in remote Game Mode to open the **Ledger Proof** drawer, or `?` / `F1` to open the in-app **Keybindings & Help** quick-reference modal. Use `[` and `]` to browse turns and `Esc` to close any open modal.

## Joining a remote Game Mode table (`--join`)

When a Steward daemon is hosting a live table behind Caddy 2 Auto-TLS (see [VPS Steward operations](../vps-operations/)) or on local loopback, connect directly to your assigned seat (`0..=5`) without passing through the offline Lobby:

```bash
# Public HTTPS Steward table (12-hour Season Mode turns by default)
cargo run -p league-tui --locked -- \
  --join https://table.example.invalid --seat 0 --preset season --save-dir ./saves-seat0

# Local loopback testing (10-minute Live Club turns; --allow-loopback-http permits localhost)
cargo run -p league-tui --locked -- \
  --join http://127.0.0.1:8470 --seat 0 --preset live-club --save-dir ./saves-seat0
```

- **SSRF-safe URL guard:** Remote `--join` requires `https://` for non-loopback hosts, resolves DNS at connect time to block private/link-local/metadata IP rebinding, and forbids HTTP redirects and URL userinfo (`user:pass@`). Literal `http://127.0.0.1:<port>` and `http://[::1]:<port>` are permitted for local development (`--allow-loopback-http` additionally allows `http://localhost:<port>`).
- **Local `.league/` Ed25519 session keystore:** On first join, `league-tui` generates a per-table, per-seat Ed25519 signing keypair inside `<save-dir>/.league/` (`0700` dir / `0600` key file on Unix; keep `<save-dir>` inside your private user profile folder on Windows) and registers its public key with the Steward. Every subsequent state poll (`X-Game-Table`, `X-Game-Seat`, `X-Game-Timestamp`, `X-Game-Nonce`, `X-Game-Signature`), market action, whisper, and sealed bundle submission is authenticated by that key; private notes and digest state persist locally in `<save-dir>/.league/remote-resume-<table>-seat-<n>.json`.
- **Tab `4: Diplomatic Desk` & barrier ticks:** Unlike offline hot-seat Club Mode, Tab `4` is enabled in remote Game Mode. Compose structured bilateral whispers pairing a typed `IntentHeader` (`SpotOffer`, `AtomicSwap`, `EscrowDeal`, `CreditCheck`, or `DiplomaticPledge`) with bounded prose, or press `t` to advance your seat's whisper barrier sub-round (`ReleaseWhisperTick`). Incoming messages and relay connectivity status refresh automatically in the background with bounded backoff.
- **`[Verified on XRPL Ledger #...]` drawer (`v` / `F3`):** Inspects the validated XRPL Testnet ledger index, `BatchV1_1` transaction hashes, and BLS12-381 `drand quicknet` round anchor for completed sweeps.
- **Submitting & waiting for sweep:** Locking your turn (`Ctrl+l` / `Ctrl+L`) signs and submits your `SealedOrderBundle` to the Steward (`[SUBMITTED k/N]` appears in the status bar while waiting for remaining seats or the scheduled `drand` round). If transient settlement backoff occurs (`503` + `Retry-After: 1`), your persisted bundle is retained automatically without re-entry.
- **Replay & opt-in scrubbed transcript export:** At `Completed` season close, End-of-Season Tab `4` exports both the verified `game-<id>.replay.json` (`e` / `Enter`) and, when requested via `t` (or `--export-transcript[=<file>]`), a separate PII- and path-scrubbed diplomatic transcript (`TranscriptExportState` stays `OffByDefault` unless explicitly opted in). Disclosed AI seats (`league-relay --join`) likewise support `--export-replay[=<file>]` and `--export-transcript[=<file>]`.

## Hand-offs, the Privacy Curtain, dead time & PINs

Each turn steps cleanly through **Sub-Pass A** (`[OPEN BOOK]`, post and cancel open offers) -> cancel lock (`begin_cancel_lock()`, switching to `[CANCEL LOCKED]`) -> **Sub-Pass B** (finalize sealed orders with cancellations locked) -> local commit/reveal and **Sweep**, advancing any `ClubBot` seats automatically without disturbing human screens.

- **Raising the Curtain:** Pressing `Ctrl+l` / `Ctrl+L` (never Shift-`L`) or hitting a timed pass deadline saves the outgoing seat's Vault notes strictly inside the host / `.seal`, clears all outgoing free-text drafts (`SeatUiState::clear_for_hand_off`), drops the outgoing `SeatObservation`, clears the alternate screen in place (`CSI 2 J` — **never** `CSI 3 J` scrollback purge), and raises the **Privacy Curtain** showing only `TableId`, Turn `t`, pass label, and next seat guild.
- **400 ms dead time on both open and lift:** Whenever a Curtain opens (hand-off, timeout, resume, or Lobby start) **or** lifts, queued terminal keys are drained and keyboard actions (`Space`, `Enter`, `q`, `Esc`, `Ctrl+C`, and post-lift actions) are held inert for **`400 ms`**. Lift dead time never consumes the arriving seat's pass clock.
- **Masked 4-digit PINs:** When PINs are enabled, pressing `Space` then `Enter` prompts for that seat's 4-digit PIN without echoing digits. Turn 1's first Curtain assigns the PIN into `.seal`; every later unlock verifies against `.seal`. Wrong PINs build zero `SeatObservation`s, and a 3rd miss resets back to the unarmed Curtain so another seat can retake the screen cleanly.
- **Public Standby (`Session Standby`):** Whenever no human seat controls the keyboard (quit, `AwaitingMandateReveal`, or halt/autosave failure showing `Autosave failed [<code>]`, Save path, and Reason), only a strictly public view renders.

## Save and resume mid-season

Running with `--save-dir <DIR>` writes atomically on every Privacy Curtain, initial PIN entry commit, and Sweep that leaves `TalkAndMarket`:

- **`club-<id>.save.json` (public):** public table state matching `SeatObservation` (no mandates, no uncommitted bundles, no notes, no PINs, no commit salts, no unannounced shocks or pre-derived VRF proofs).
- **`club-<id>.seal` (private local-trust sidecar):** dealt mandates, pre-derived VRF proofs, `drawn_shocks`, Phase-2 drafts, Vault notes, commit salt entropy, and 4-digit PINs. Honest hot-seat players must not open `.seal` while a season is active.

Resume any time by pointing `--resume` at your saved `.save.json` file (or a directory holding one):

```bash
cargo run -p league-tui --locked -- --resume ./saves/club-1.save.json
```

How `--resume` behaves in different situations:

- **In-season resume (`TalkAndMarket`):** Advances any leading `ClubBot` turns up to the active human seat, **always opens behind a Privacy Curtain** (requiring that seat's PIN if enabled) with zero seat views built beforehand, keeps your saved clock mode unless overridden on the CLI, and restarts that seat's pass clock at its full per-pass budget.
- **Post-season resume (`AwaitingMandateReveal` or `Completed`):** Opens directly on the public `Session Standby` reveal screen (`Reveals: k/N`) or the 4-tab End-of-Season screen so you can finish reveals or retry replay export without a Curtain.
- **Moving or exporting into another `--save-dir`:** Targeting an empty or new directory creates it and exports normally (wiping the resumed `.seal` on clean export). Targeting a directory that holds another active `club-*.seal` refuses with `UNFINISHED_SEASON_EXISTS`, and targeting one with matching `club-<id>.*` files refuses with `SEASON_SAVE_EXISTS` (except when retrying replay export into a directory that already holds only a byte-identical `club-<id>.replay.json`).
- **Leftover `.seal` cleanup after moving directories:** An in-season resume into a different `--save-dir` leaves the original directory's `club-<id>.save.json` and `.seal` untouched until you either export the replay in that session or save in the new directory, quit, and remove the old leftover copy by hand. Never rename or move `club-<id>.save.json`, `.seal`, or `.replay.json` manually; use `--resume ... --save-dir <EMPTY_DIR>` instead.

## Closing a season & exporting the replay

When Step 8 rolls a close (`Turns 24..=32`), the turn moves to `AwaitingMandateReveal`.

1. **Standby mandate reveals (`AwaitingMandateReveal`):** The screen stays on the strictly public standby counter (`Reveals: k/N`) showing **zero** mandates until all `N` seat reveals are submitted (`Enter` or `Space`).
2. **End-of-Season 4-tab summary (`Completed`):** Submitting the final reveal calls `finalize_season()` and opens four tabs:
   - `1: Scoreboard` — ranked `FinalScoreboard` and standings ties.
   - `2: Mandates` — every seat's unsealed Turn-1 `PrivateMandate`, earned `MandateBonus`, and deterministic turn-number `Provenance:` summary (`T<n>` project delivery turns, `S<p>@T<n>` active-partner fills, continuous refined holding turns, or credit rating trajectory across `T1..=T{close}`).
   - `3: Metrics & Marks` — close-marking splits (`HoldingMark`) and `SeatSeasonMetrics` solvency/honor stats (`c` toggles plain codes).
   - `4: Replay Export` — press `e` or `Enter` to serialize, verify, and atomically write `club-<id>.replay.json`, then automatically wipe the private `.seal` file. If another season's replay already occupies the target path, export refuses `REPLAY_TARGET_EXISTS` without overwriting it; if export fails (for instance an unwritable directory), `.seal` stays intact on disk, Tab 4 displays the exact `TUI_REPLAY_EXPORT_FAILED` or `REPLAY_TARGET_EXISTS` reason and hint, and exiting returns CLI exit code **`3`** (partial success) so you can resolve the path or retry into another `--save-dir`.

## Keyboard reference

| Context | Keys | Action |
| --- | --- | --- |
| **Lobby** | `Up` / `Down` / `Tab` / `BackTab` | Select row |
| **Lobby** | `Left` / `Right` / `+` / `-` / `Space` | Adjust seats (`4–6`), toggle Human/Bot, adjust clock (`180–300 s`), toggle Untimed (`Space`) or PINs |
| **Lobby** | `0`–`9` / `Backspace` | Edit clear `SeedPool::Dev` seed (`0..=9999`) on Seed row |
| **Lobby** | `Enter` | Start Club Mode table (`Start Club Mode Table` row) |
| **Turn** | `1`–`4`, `Tab`, `BackTab` | Switch enabled centre tabs (`4` enabled in remote `--join`, disabled in offline Club Mode) |
| **Turn** | `?` / `F1` | Open or close the Keybindings & Help quick-reference modal |
| **Turn** | `F6` | Cycle focus across Ledger, Centre Tabs, and Private Vault |
| **Turn** | `[` / `]` | Cycle action kind, bundle section, or Chronicle receipt turn |
| **Turn** | `Up` / `Down` / `PageUp` / `PageDown` / `Home` | Select row or scroll focused panel / active modal |
| **Turn** | `Left` / `Right` / `+` / `-` / `Space` | Adjust field or toggle What-If assumption |
| **Turn** | `e` / `n` / `t` | Quick-fill composer numeric fields via `EDIT DRAFT` (`e` on Tabs 1–3, e.g. `amt=5 px=10`; `Enter` applies, `Esc` cancels) or edit whisper text via `EDIT WHISPER` (`e` on Tab 4 in `--join`; `Enter`/`Esc` done, `Ctrl+u` clear); edit Private Vault scratchpad via `EDIT NOTES` (`n`; `Enter`/`Esc` saves and exits); release whisper tick (`t` in `--join`) |
| **Turn** | `Enter` / `p` / `Del` / `Backspace` / `X` | Submit action, stage bundle, run What-If (`p`), or clear staged entries (`X` clears all) |
| **Turn / EOS** | `c` | Toggle in-world guild commodity names + `[CODE]` vs plain `[CODE]` |
| **Turn** | `d` | Expand or collapse the deterministic **Previously This Season** resume digest |
| **Turn** | `r` / `F2`, `v` / `F3` | Open or close Sweep Chronicle (`r`/`F2`) or XRPL Ledger Proof drawer (`v`/`F3`) |
| **Turn** | `Ctrl+l` / `Ctrl+L` | Lock active pass / submit remote turn bundle |
| **Curtain** | `Space` then `Enter` (+ 4 digits + `Enter` if PINs on) | Lift Privacy Curtain after `400 ms` dead time (`Esc` cancels PIN entry back to the Curtain) |
| **Post-Season** | `Enter` / `Space` | Submit next mandate reveal during `AwaitingMandateReveal` |
| **End of Season** | `1`–`4`, `Tab`, `Left`/`Right`, `e`/`Enter`, `t` | Switch End-of-Season tabs, export verified replay (`e`/`Enter`), or export opt-in transcript (`t` in `--join`) |
| **Global** | `Esc` | Close an open modal (Help, Sweep Chronicle, Ledger Proof), exit edit mode (`EDIT DRAFT` / `EDIT NOTES` / `EDIT WHISPER`), or cancel PIN entry first; quits cleanly only when no modal, edit mode, or PIN prompt is active (inert during `400 ms` Curtain dead time) |
| **Global** | `q` / `Ctrl+c` | Quit cleanly (inert during `400 ms` Curtain dead time; `Ctrl+c` also exits from edit modes) |

## Troubleshooting common errors

- **`TTY_REQUIRED` (exit `1`):** `league-tui` was started without an interactive terminal (for example, `docker run` without `-it` or with piped `stdin`). Re-run inside a real terminal or add `-it` to `docker run`.
- **`UNFINISHED_SEASON_EXISTS` / `SEASON_SAVE_EXISTS` (exit `1`):** The target `--save-dir` already holds an unfinished `club-*.seal` or matching `club-<id>.*` files. Resume the active save with `--resume <save-dir>/club-<id>.save.json`, finish and export its replay, or point `--save-dir` to an empty directory.
- **Remote `--join` seat or connection errors:** Confirm `--seat` is within `0..seats-1`, targets a `Human` seat (not an AI seat), and matches the table's `--preset` (`season` vs `live-club`). Local `http://localhost:<port>` testing requires `--allow-loopback-http`. If you see `CLOCK_SKEW` (`401`), sync your system clock (`±60 s` window). On transient `503` responses, `league-tui` keeps your staged bundle and backs off polling automatically.
- **Exit code `3` (`TUI_REPLAY_EXPORT_FAILED` / `REPLAY_TARGET_EXISTS`):** The season finalized cleanly, but writing `club-<id>.replay.json` or wiping `.seal` failed (for instance, an unwritable directory or an existing replay file). Your `.seal` stays intact on disk; fix permissions or re-run `--resume <save-dir>/club-<id>.save.json --save-dir <empty-dir>` to complete replay export cleanly.
