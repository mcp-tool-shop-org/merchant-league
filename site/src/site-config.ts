import type { SiteConfig } from '@mcptoolshop/site-theme';

export const config: SiteConfig = {
  title: 'Merchant League',
  description:
    'A slow-turn trading and politics game for four to six seats, people or AI players, on the XRP Ledger Testnet. Offline Club Mode, Evaluation Mode, and Game Mode Phases 0–3 on stand-alone xrpld are playable from source. Tagged releases are source-only prototypes.',
  logoBadge: 'ML',
  brandName: 'merchant-league',
  repoUrl: 'https://github.com/mcp-tool-shop-org/merchant-league',
  footerText:
    'MIT Licensed — built by <a href="https://mcp-tool-shop.github.io/" style="color:var(--color-muted);text-decoration:underline">MCP Tool Shop</a>',

  hero: {
    badge: 'Prototype · source only',
    headline: 'Merchant League',
    headlineAccent: 'trade, bargain and vote on the XRPL Testnet.',
    description:
      'A slow-turn game for four to six seats. Each seat makes what its neighbours need, so every deal matters and nobody wins alone. Offline <strong>Club Mode</strong> in <code>league-tui</code>, automated <strong>Evaluation Mode</strong> (<code>league-eval</code> + <code>league-scorer</code>), and <strong>Game Mode Phases 0–3</strong> (<code>league-steward</code> on stand-alone <code>xrpld 3.4.1</code>, Ed25519 whispers, 3-wave Phoenix recovery, Diplomatic Desk, and loopback <code>--join</code>) are built and verified from source. Public-Testnet Game Mode networking and Playtest 1 (Phase 4) are next. Source-only prototype, with no published binaries or container image. Testnet only, with no real money.',
    primaryCta: { href: 'https://github.com/mcp-tool-shop-org/merchant-league', label: 'View on GitHub' },
    secondaryCta: { href: 'handbook/', label: 'Read the Handbook' },
    previews: [
      { label: 'Clone', code: 'git clone https://github.com/mcp-tool-shop-org/merchant-league.git' },
      { label: 'Play', code: 'cargo run -p league-tui --locked -- --save-dir ./saves' },
      { label: 'Test', code: 'cargo test --workspace --locked' },
    ],
  },

  sections: [
    {
      kind: 'features',
      id: 'game',
      title: 'The game',
      subtitle: 'What a season at the table looks like.',
      features: [
        {
          title: 'A ring of merchants',
          desc: 'Each seat produces its own raw good and needs other seats’ goods to pay upkeep, run workshops and deliver to shared projects. No seat, and no small group, can prosper alone.',
        },
        {
          title: 'Simultaneous turns',
          desc: 'Talk and trade in the open market, commit your orders in secret, then every seat’s orders resolve at once by the same rules.',
        },
        {
          title: 'Politics',
          desc: 'Councils set tariffs, cartels can open private markets, and charters rotate between seats through the season.',
        },
        {
          title: 'A season with no perfect ending',
          desc: 'Seasons last 24 to 32 turns. Shocks are forecast publicly a turn before they land, and the last turn is rolled with BLS12-381 drand quicknet beacons.',
        },
        {
          title: 'Scoring that keeps everyone playing',
          desc: 'Net worth at the close plus a hidden objective card dealt at the start, so every seat has a reason to play until the final turn.',
        },
        {
          title: 'Checked tables',
          desc: 'Every table is generated from a seed and checked before it is dealt: each seat’s starting value sits within 3% of the table’s average, and within 7% by what it adds to every group of seats.',
        },
      ],
    },
    {
      kind: 'data-table',
      id: 'modes',
      title: 'Two ways to play',
      subtitle: 'One rules engine; a game replays exactly from its seed and its log.',
      columns: ['Mode', 'Where it runs', 'Who it’s for'],
      rows: [
        ['Game mode', 'XRPL Testnet clearing (Phases 0–3 proven on stand-alone xrpld 3.4.1 & loopback --join; Phase 4 public Testnet next)', 'People, alone or with disclosed AI seats'],
        [
          'Club & evaluation modes',
          'Offline hot-seat terminal (Club Mode) or local stand-alone xrpld in Docker, closing ledgers in milliseconds (Eval Mode)',
          'Local hot-seat play and fixed-scaffold AI benchmarks',
        ],
      ],
    },
    {
      kind: 'data-table',
      id: 'built',
      title: 'What is built',
      subtitle: 'A 13-crate Rust workspace: rules engine, no_std seat UI, Steward XRPL settlement, Evaluation Mode, and terminal host (a source-only prototype).',
      columns: ['Crate', 'What it does'],
      rows: [
        ['league-core', 'Pure-state rules engine: turn phases, contracts, scoring, whole-unit close marks, exact replay, offline BLS12-381 drand quicknet verification, state predicates, and ClubHost / EvalHost'],
        ['league-error', 'Shared #![no_std] structured error shape and credential/secret text scrubber'],
        ['league-seat-types', '#![no_std] seat-safe observations, preview DTOs, turn intents, and terminal view models'],
        ['league-seat-ui', '#![no_std] Lobby, composer, Diplomatic Desk, ledger drawer, accessibility (NO_COLOR, --screen-reader), reveal, and end-of-season renderers'],
        ['league-gen', 'Table generator with LP and Shapley fairness checks, commodity glossary, and disjoint seed pools'],
        ['league-ledger', 'XRPL Testnet client (network_id 1 only; refuses every other network)'],
        ['league-standalone', 'Pinned, resource-capped stand-alone xrpld 3.4.1 Docker harness and conformance suite'],
        ['league-steward', 'Game Mode Steward settlement (BatchV1_1 + Clawback, DelegateSet Standing Regent, MemoData firewall), Archivist mirror, 3-wave Phoenix rehydrator, and loopback --join coordinator'],
        ['league-season', 'Testnet reset registry and wipe detection driving Phoenix state rehydration'],
        ['league-relay', 'AI-seat HTTP relay (local and OpenRouter), Ed25519 whisper relay with typed IntentHeaders, --join remote AI seats, and --preview-tool arms'],
        ['league-eval', 'Evaluation Mode harness (play, branch, select across talk and silent arms, scripted baselines, seed-block, blind inputs, verify-checkpoints, freeze, join, and seed-clustered report)'],
        ['league-scorer', 'Arm-blind, deterministic decision scorer for Evaluation Mode (candidates, score)'],
        ['league-tui', 'Terminal client for offline Club Mode and loopback Game Mode (--join, Diplomatic Desk, verified-on-ledger drawer, .league/ Ed25519 keystore, presets, opt-in scrubbed transcripts)'],
      ],
    },
    {
      kind: 'code-cards',
      id: 'build',
      title: 'Build from source',
      subtitle: 'You need Rust; the pinned toolchain (1.100.0) installs itself on the first build.',
      cards: [
        {
          title: 'Play offline Club Mode',
          code: 'git clone https://github.com/mcp-tool-shop-org/merchant-league.git\ncd merchant-league\ncargo run -p league-tui --locked -- --save-dir ./saves',
        },
        {
          title: 'Test workspace & stand-alone xrpld Steward suite',
          code: 'cargo test --workspace --locked\nLEAGUE_XRPLD_LIVE=full cargo test \\\n  -p league-standalone -p league-steward --locked -- --test-threads=1',
        },
      ],
    },
  ],
};
