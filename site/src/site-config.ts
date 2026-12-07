import type { DefaultSiteConfig } from '@mcptoolshop/site-theme';

const base = import.meta.env.BASE_URL.endsWith('/')
  ? import.meta.env.BASE_URL
  : `${import.meta.env.BASE_URL}/`;

export const config: DefaultSiteConfig = {
  title: 'Merchant League',
  description:
    'A slow-turn trading and politics game for four to six seats, people or AI players, on the XRP Ledger Testnet. Offline Club Mode, Evaluation Mode, and Game Mode Phases 0–4 (qualified live on public XRPL Testnet + Linux VPS Caddy 2 pack) are built from source. Tagged releases are source-only prototypes.',
  logoBadge: 'ML',
  brandName: 'Merchant League',
  repoUrl: 'https://github.com/mcp-tool-shop-org/merchant-league',
  footerText:
    'MIT Licensed — built by <a href="https://mcp-tool-shop.github.io/" style="color:var(--color-muted);text-decoration:underline">MCP Tool Shop</a>',

  hero: {
    badge: 'Prototype · source only',
    headline: 'Merchant League',
    headlineAccent: '— trade, bargain and vote on the XRPL Testnet.',
    description:
      'A slow-turn trading and politics game for four to six seats on the XRPL Testnet. Each seat makes what its neighbours need, so every deal matters and nobody wins alone. Play offline hot-seat <strong>Club Mode</strong> in your terminal or host a remote <strong>Game Mode</strong> table from source. Testnet only, with no real money.',
    primaryCta: { href: 'https://github.com/mcp-tool-shop-org/merchant-league', label: 'View on GitHub' },
    secondaryCta: { href: `${base}handbook/`, label: 'Read the Handbook' },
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
        ['Game mode', 'Public XRPL Testnet (network_id = 1) behind Caddy 2 Auto-TLS with remote HTTPS --join.', 'People, alone or with disclosed AI seats.'],
        ['Club & evaluation modes', 'Offline hot-seat terminal (Club Mode) or local stand-alone xrpld in Docker (Eval Mode).', 'Local hot-seat play and fixed-scaffold AI benchmarks.'],
      ],
    },
    {
      kind: 'data-table',
      id: 'built',
      title: 'What is built',
      subtitle: 'A 13-crate Rust workspace: rules engine, no_std seat UI, production Steward XRPL daemon, Evaluation Mode, and terminal host (see the Architecture handbook for full internals).',
      columns: ['Crate', 'What it does'],
      rows: [
        ['league-core', 'Pure-state rules engine for turn phases, contracts, scoring, drand verification, and exact replay.'],
        ['league-error', 'Shared #![no_std] structured error shape and credential text scrubber.'],
        ['league-seat-types', '#![no_std] seat-safe observations, preview DTOs, turn intents, and terminal view models.'],
        ['league-seat-ui', '#![no_std] lobby, composer, Diplomatic Desk, ledger drawer, and accessible renderers.'],
        ['league-gen', 'Table generator with LP and Shapley fairness checks, commodity glossary, and disjoint seed pools.'],
        ['league-ledger', 'XRPL Testnet client with multi-endpoint RPC failover and 8-amendment checks (refuses non-Testnet networks).'],
        ['league-standalone', 'Pinned, resource-capped stand-alone xrpld 3.4.1 Docker harness and conformance suite.'],
        ['league-steward', 'Game Mode Steward daemon handling BatchV1_1/Clawback clearing, SQLite WAL recovery, and Phoenix rehydration.'],
        ['league-season', 'Testnet reset registry and wipe detection driving Phoenix state rehydration.'],
        ['league-relay', 'AI-seat HTTP and Ed25519 whisper relay with --join remote seats, --preview-tool arms, and --schema-profile.'],
        ['league-eval', 'Evaluation Mode harness for branched talk/silent benchmarks, blind inputs, and per-trigger clustered reports.'],
        ['league-scorer', 'Arm-blind, deterministic decision scorer for Evaluation Mode candidates.'],
        ['league-tui', 'Terminal client for offline Club Mode and remote Game Mode (--join, Diplomatic Desk, keystore).'],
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
          title: 'Preflight public Testnet & run workspace tests',
          code: 'cargo test --workspace --locked\ncargo run -p league-steward --bin league-steward --locked -- preflight',
        },
      ],
    },
  ],
};
