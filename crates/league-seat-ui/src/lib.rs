#![no_std]
#![forbid(unsafe_code)]
#![forbid(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::disallowed_macros
)]
//! Seat-safe `no_std` + `alloc` Merchant League UI view-model builder.
//!
//! Depends strictly on `league-seat-types` (never on `std`, `ratatui`, `crossterm`, `league-core`,
//! `league-gen`, or `league-standalone`). Every public entry point takes only concrete,
//! allow-listed `league-seat-types` values and local UI state, returning plain owned view-model
//! values ([`SeatScreenView`] / [`Action`]) for the trusted `league-tui` host to draw
//! (`docs/club-mode-design.md` §2.3).

extern crate alloc;

mod composer;
mod render;
mod state;

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec;

use league_seat_types::{
    AssetId, CommodityDisplayMap, CurtainPinPrompt, NUMERAIRE_DISPLAY_LABEL, Seat, SeatKeyCode,
    SeatKeyEvent, SeatObservation, SeatScreenView, SeatState, TableId, Turn, TurnPhase, ViewAlign,
    ViewLabel, ViewPanel, ViewRow, ViewportSize,
};

pub use state::{
    BundleSection, CenterTab, EndOfSeasonStep, EndOfSeasonTab, EndOfSeasonUiState, FocusZone,
    LobbyAction, LobbyState, LobbyStep, MarketActionKind, PassKind, SeatUiSelection, SeatUiState,
    SeatUiStep,
};

/// The title screen's lines, top to bottom.
pub const TITLE_LINES: [&str; 3] = [
    "Merchant League",
    "A trading game on the XRPL Testnet. No real money.",
    "Not playable yet. Press q to quit.",
];

/// What a key press asks the seat UI to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Leave the client.
    Quit,
    /// Nothing: the key has no meaning on this screen.
    Ignore,
}

/// Map a plain seat key press to an [`Action`]. `q`, `Esc` and Ctrl-C quit (never auto-repeats).
#[must_use]
pub const fn action_for(key: SeatKeyEvent) -> Action {
    if key.is_repeat {
        return Action::Ignore;
    }
    match key.code {
        SeatKeyCode::Char('q') | SeatKeyCode::Esc => Action::Quit,
        SeatKeyCode::Char('c') if key.modifiers.ctrl => Action::Quit,
        _ => Action::Ignore,
    }
}

/// Build the title screen view model as plain owned data for the host to draw.
#[must_use]
pub fn title_view() -> SeatScreenView {
    let rows = TITLE_LINES
        .iter()
        .map(|line| ViewRow::from_plain((*line).to_owned()))
        .collect();
    SeatScreenView::single_panel(ViewPanel {
        title: None,
        alignment: ViewAlign::Center,
        bordered: true,
        tabs: None,
        table: None,
        rows,
        selected_row: None,
        scroll: None,
    })
}

/// Renders one turn screen for `obs.seat` using solely [`SeatObservation`], `state`,
/// [`CommodityDisplayMap`], and `viewport`.
#[must_use]
pub fn render_turn_screen(
    obs: &SeatObservation,
    state: &SeatUiState,
    pass: PassKind,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
) -> SeatScreenView {
    render::build_turn_screen(obs, state, pass, commodities, viewport)
}

/// Applies one single [`SeatKeyEvent`] to `state`, emitting the updated [`SeatScreenView`],
/// updated [`SeatUiState`], and optional seat-to-host [`league_seat_types::SeatIntent`].
#[must_use]
pub fn handle_seat_key(
    obs: &SeatObservation,
    mut state: SeatUiState,
    pass: PassKind,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> SeatUiStep {
    let intent = composer::apply_seat_key(obs, &mut state, commodities, viewport, key);
    let view = render::build_turn_screen(obs, &state, pass, commodities, viewport);
    SeatUiStep {
        view,
        state,
        intent,
    }
}

/// Applies `NO_COLOR` / `--no-color` palette stripping and `--screen-reader` linear
/// borderless formatting to a rendered [`SeatScreenView`].
#[must_use]
pub fn apply_accessibility(
    view: SeatScreenView,
    no_color: bool,
    screen_reader: bool,
) -> SeatScreenView {
    render::apply_view_accessibility(view, no_color, screen_reader)
}

/// Renders the hot-seat Privacy Curtain holding strictly `table_id`, `turn`, `pass`,
/// `next_seat`'s guild name, and any masked PIN prompt until confirmation completes.
#[must_use]
pub fn curtain_view(
    table_id: TableId,
    turn: Turn,
    pass: PassKind,
    next_seat: Seat,
    viewport: ViewportSize,
    space_armed: bool,
    pin_prompt: CurtainPinPrompt,
) -> SeatScreenView {
    render::build_curtain_view(
        table_id,
        turn,
        pass,
        next_seat,
        viewport,
        space_armed,
        pin_prompt,
    )
}

/// Renders a strictly public session-standby view when no human seat controls the keyboard
/// (after quit, at season close, or on a pass-advance error), containing zero seat private state.
#[must_use]
pub fn neutral_session_view(
    table_id: TableId,
    turn: Turn,
    phase: TurnPhase,
    pass: PassKind,
    quit_requested: bool,
    halted_on_error: bool,
    viewport: ViewportSize,
) -> SeatScreenView {
    render::build_neutral_session_view(
        table_id,
        turn,
        phase,
        pass,
        quit_requested,
        halted_on_error,
        viewport,
    )
}

/// Renders the Club Mode pre-game Lobby screen using strictly pure UI state and CLI overrides.
#[must_use]
pub fn render_lobby_screen(
    state: &LobbyState,
    overrides: league_seat_types::LobbyCliOverrides,
    viewport: ViewportSize,
) -> SeatScreenView {
    render::build_lobby_screen(state, overrides, viewport)
}

/// Handles one key event inside the Club Mode Lobby screen.
#[must_use]
pub fn handle_lobby_key(
    mut state: LobbyState,
    overrides: league_seat_types::LobbyCliOverrides,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> LobbyStep {
    let action = composer::apply_lobby_key(&mut state, overrides, key);
    let view = render::build_lobby_screen(&state, overrides, viewport);
    LobbyStep {
        view,
        state,
        action,
    }
}

/// Renders the strictly public `AwaitingMandateReveal` standby view showing only revealed counts
/// (`0/N..N-1/N`) without revealing any Turn-1 Private Charter Mandate before finalization.
#[must_use]
pub fn render_awaiting_reveal_screen(
    table_id: TableId,
    turn: Turn,
    progress: league_seat_types::AwaitingRevealProgress,
    viewport: ViewportSize,
) -> SeatScreenView {
    render::build_awaiting_reveal_screen(table_id, turn, progress, viewport)
}

/// Handles one key event while the table is in `TurnPhase::AwaitingMandateReveal`.
#[must_use]
pub fn handle_awaiting_reveal_key(key: SeatKeyEvent) -> Option<league_seat_types::SeatIntent> {
    composer::apply_awaiting_reveal_key(key)
}

/// Renders the 4-tab End-of-Season screen once `finalize_season()` has completed (`TurnPhase::Completed`).
#[must_use]
pub fn render_end_of_season_screen(
    data: &league_seat_types::EndOfSeasonData,
    state: &EndOfSeasonUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
) -> SeatScreenView {
    render::build_end_of_season_screen(data, state, commodities, viewport)
}

/// Handles one key event inside the 4-tab End-of-Season screen.
#[must_use]
pub fn handle_end_of_season_key(
    data: &league_seat_types::EndOfSeasonData,
    mut state: EndOfSeasonUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> EndOfSeasonStep {
    let intent = composer::apply_end_of_season_key(data, &mut state, key);
    let view = render::build_end_of_season_screen(data, &state, commodities, viewport);
    EndOfSeasonStep {
        view,
        state,
        intent,
    }
}

/// Build one seat's minimal observation view model from [`SeatObservation`] alone.
#[must_use]
pub fn render_seat(obs: &SeatObservation) -> SeatScreenView {
    render_seat_view(obs, NUMERAIRE_DISPLAY_LABEL, None, false)
}

/// Build one seat's observation view model alongside table commodity display names from
/// [`CommodityDisplayMap`].
#[must_use]
pub fn render_seat_with_commodities(
    obs: &SeatObservation,
    commodities: &CommodityDisplayMap,
    plain_codes: bool,
) -> SeatScreenView {
    let cred_label = commodities
        .format_asset(AssetId::Cred, plain_codes)
        .unwrap_or_else(|| NUMERAIRE_DISPLAY_LABEL.to_owned());
    render_seat_view(obs, &cred_label, Some(commodities), plain_codes)
}

fn format_own_mandate_line(own_mandate: Option<&league_seat_types::PrivateMandate>) -> String {
    match own_mandate {
        Some(mandate) => format!(
            "Own Mandate: {:?} (+{} eq)",
            mandate.kind, mandate.bonus_equity
        ),
        None => "Own Mandate: none attached".to_owned(),
    }
}

fn render_seat_view(
    obs: &SeatObservation,
    cred_label: &str,
    commodities: Option<&CommodityDisplayMap>,
    plain_codes: bool,
) -> SeatScreenView {
    let seat_state: Option<&SeatState> = obs.seats.get(usize::from(obs.seat));
    let (cred_balance, cred_debt, tier_label) = match seat_state {
        Some(s) => (s.cred, s.cred_debt, format!("{:?}", s.credit_tier)),
        None => (0, 0, "Unknown".to_owned()),
    };
    let upkeep_label = obs
        .spec
        .seats
        .get(usize::from(obs.seat))
        .map(|cfg| {
            let asset = AssetId::Refined(cfg.upkeep_good);
            commodities
                .and_then(|m| m.format_asset(asset, plain_codes))
                .unwrap_or_else(|| format!("Refined({})", cfg.upkeep_good))
        })
        .unwrap_or_else(|| "None".to_owned());
    let mandate_line = format_own_mandate_line(obs.own_mandate());
    let rows = vec![
        ViewRow::from_plain(format!(
            "Table #{} | Turn {} ({:?}) | Seat {}",
            obs.table_id.0, obs.turn, obs.phase, obs.seat
        )),
        ViewRow::from_plain(format!(
            "{cred_label}: {cred_balance} | Debt: {cred_debt} | Tier: {tier_label}"
        )),
        ViewRow::from_plain(format!("Upkeep Good: {upkeep_label}")),
        ViewRow::from_plain(mandate_line),
        ViewRow::from_plain(format!(
            "Receipts: {} | Forecasts: {} | Hints: {}",
            obs.public_receipts.len(),
            obs.public_forecasts.len(),
            obs.auditor_hints().len()
        )),
    ];
    SeatScreenView::single_panel(ViewPanel {
        title: Some(ViewLabel::plain(format!("Seat {} View", obs.seat))),
        alignment: ViewAlign::Left,
        bordered: true,
        tabs: None,
        table: None,
        rows,
        selected_row: None,
        scroll: None,
    })
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use league_seat_types::{
        ActiveCharter, ActiveShock, AssetId, AtomicSwapProposal, AuditorShockHint,
        BondSettlementMode, BondSpec, BundleDraftAction, COMMODITY_DISPLAY_CATALOG, CartelDomain,
        CharterRole, CheckStatus, CoalitionReach, CommitmentHash, CommodityDisplayMap,
        CouncilPlatform, CredOffer, CreditCheck, CreditTier, CurtainPinPrompt, DualEscrowProposal,
        DualEscrowVault, EscrowStatus, FillKind, FillRecord, FundamentalParities, GoodScarcity,
        GradedMandateCard, HoldingMark, IntentPledge, IntentTarget, MandateKind, MarketAction,
        NUMERAIRE_CODE, NUMERAIRE_DISPLAY_LABEL, OfferSide, PreviewTieMode, PrivateMandate,
        PublicSweepReceipt, PublicTableSpec, RecipeCover, RefusedActionPreview, RegentDoctrine,
        STATE_PREDICATES_VERSION, SealedOrderBundle, SeasonEndAndMarks, Seat, SeatCommodityDisplay,
        SeatConfig, SeatIdentity, SeatIntentKind, SeatKeyCode, SeatKeyEvent, SeatKeyModifiers,
        SeatObservation, SeatObservationPublicParts, SeatSpoilagePreview, SeatState,
        SeatStatePredicates, SeatUpkeepPreview, ShockForecastEvent, ShockKind,
        SpoilageAndConversion, Step0To7SweepSummary, TableId, TableMode, TokenEscrowVault, Turn,
        TurnPhase, UpkeepAndDebt, ViewAlign, ViewColor, ViewLayoutMode, ViewZoneId, ViewportSize,
        WhatIfPreview, format_numeraire_display, scrub_secret_text,
    };

    use crate::{
        Action, CenterTab, EndOfSeasonTab, EndOfSeasonUiState, LobbyAction, LobbyState, PassKind,
        SeatUiState, TITLE_LINES, action_for, curtain_view, format_own_mandate_line,
        handle_awaiting_reveal_key, handle_end_of_season_key, handle_lobby_key, handle_seat_key,
        neutral_session_view, render, render_awaiting_reveal_screen, render_end_of_season_screen,
        render_lobby_screen, render_seat, render_seat_with_commodities, render_turn_screen,
        title_view,
    };

    fn key(code: SeatKeyCode, modifiers: SeatKeyModifiers) -> SeatKeyEvent {
        SeatKeyEvent::new(code, modifiers)
    }

    fn sample_seat_observation() -> SeatObservation {
        let spec = PublicTableSpec {
            table_id: TableId(202_611),
            mode: TableMode::Club,
            seat_count: 4,
            seats: vec![SeatConfig {
                seat: 0,
                identity: SeatIdentity::Human,
                initial_cred: 15_000,
                raw_yield_per_turn: 10_000,
                refined_project_value: 2_000,
                upkeep_good: 3,
                upkeep_amount: 1_800,
                initial_raw_tariff_bps: 800,
                initial_refined_tariff_bps: 600,
                perishable_decay_bps: 2_000,
                regent: Some(RegentDoctrine {
                    risk_tolerance_bps: 5_000,
                    min_raw_reserve: 1_000,
                    auto_cash_due_claims: true,
                }),
                converters: Vec::new(),
            }],
            projects: Vec::new(),
            closing_hazard_bps: [3_500; 8],
            mandate_deck: vec![GradedMandateCard {
                card_id: 1,
                kind: MandateKind::MaintainCleanCredit {
                    min_tier: CreditTier::Bbb,
                },
                difficulty_completion_bps: 10_000,
                bonus_equity: 3_000,
            }],
            drand_schedule: None,
            eval_vrf_pubkey: None,
            town_import_premium_bps: 22_500,
            works_stipend_per_unit_cred: 350,
            mandate_alpha_bps: 250,
            cancel_lock_bps: 2_500,
            wash_round_trip_min_units: 1_000,
            wash_freeze_bond_cred: 500,
            wash_freeze_bounty_cred: 500,
        };
        let predicates = SeatStatePredicates {
            version: STATE_PREDICATES_VERSION,
            table_id: TableId(202_611),
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            seat: 0,
            upkeep: UpkeepAndDebt {
                upkeep_good: 3,
                owed_units: 1_800,
                held_units: 0,
                held_on_own_resting_sells: 0,
                shortfall_units: 1_800,
                debt_added_at_sweep: 3_600,
                interest_bps: 400,
            },
            spoilage: SpoilageAndConversion {
                own_raw_good: 0,
                own_raw_yield_at_sweep: 10_000,
                spoilage_bps_by_good: vec![2_000; 4],
                spoil_units_held_by_good: vec![2_000, 0, 0, 0],
                spoil_units_on_resting_offers: 0,
                spoil_units_total: 2_000,
                workshop_capacity_runs_left: 4,
                recipes: Vec::new(),
            },
            scarcity: vec![GoodScarcity {
                good: AssetId::Raw(0),
                producer_seat: 0,
                own_units: 0,
                table_units_held: 0,
                open_book_units_offered: 0,
                open_book_units_bid: 0,
                domain_book_units_offered: 0,
                domain_book_units_bid: 0,
                seats_needing: 2,
                open_book_tariff_bps: 800,
            }],
            coalitions: vec![CoalitionReach {
                members: vec![0, 1],
                upkeep_goods_makeable: Vec::new(),
                upkeep_goods_not_makeable: vec![3, 0],
            }],
            season_end: SeasonEndAndMarks {
                season_closed: false,
                turns_until_earliest_close: 23,
                turns_until_latest_close: 31,
                holdings: Vec::new(),
                projects: Vec::new(),
            },
            cancel_locked: false,
        };
        let _ = (
            ActiveShock {
                target_seat: 0,
                kind: ShockKind::DemandSurge,
                magnitude_bps: 0,
                expires_after_turn: 1,
            },
            CharterRole::OracleAuditor,
            CommitmentHash([0xAA; 32]),
            COMMODITY_DISPLAY_CATALOG.len(),
        );
        SeatObservation::unmandated(SeatObservationPublicParts {
            seat: 0,
            table_id: TableId(202_611),
            turn: 1,
            phase: TurnPhase::TalkAndMarket,
            cancel_locked: false,
            trade_minister: 0,
            cartel_chair: None,
            spec,
            parities: FundamentalParities {
                cred_per_unit: 1_000,
                raw_per_unit: vec![1_000; 4],
                refined_per_unit: vec![2_000; 4],
            },
            seats: vec![SeatState {
                seat: 0,
                identity: SeatIdentity::Human,
                cred: 15_000,
                cred_debt: 0,
                raw: vec![0; 4],
                refined: vec![0; 4],
                project_equity: 0,
                raw_tariff_bps: 800,
                refined_tariff_bps: 600,
                credit_tier: CreditTier::Aaa,
                hard_credit_defaults: 0,
                bond_breaches: 0,
                broken_promises: 0,
                honor_penalties: 0,
                consecutive_misses: 0,
                consecutive_zero_production_turns: 0,
                wash_frozen_until_turn: 0,
            }],
            offers: BTreeMap::new(),
            checks: BTreeMap::new(),
            escrows: BTreeMap::new(),
            dual_escrows: BTreeMap::new(),
            pledges: BTreeMap::new(),
            audited_pledges: BTreeSet::new(),
            domains: Vec::new(),
            council_platforms: BTreeMap::new(),
            charters: Vec::new(),
            active_shocks: Vec::new(),
            public_forecasts: Vec::new(),
            auditor_hints: vec![AuditorShockHint {
                hint_turn: 1,
                forecast_turn: 2,
                realize_turn: 3,
                target_seat: 1,
                kind: ShockKind::DemandSurge,
            }],
            next_offer_id: 1,
            next_check_id: 1,
            next_escrow_id: 1,
            delivery_ledger: BTreeMap::new(),
            last_potentials: vec![15_000; 4],
            pending_town_import_cred_spent: 0,
            fill_log: Vec::new(),
            pending_wash_freezes: Vec::new(),
            eval_vrf_pubkey: None,
            baseline_predicates: predicates,
            public_receipts: Vec::new(),
        })
    }

    #[test]
    fn q_esc_and_ctrl_c_quit_and_others_ignore() {
        assert_eq!(
            action_for(key(SeatKeyCode::Char('q'), SeatKeyModifiers::NONE)),
            Action::Quit
        );
        assert_eq!(
            action_for(key(SeatKeyCode::Esc, SeatKeyModifiers::NONE)),
            Action::Quit
        );
        assert_eq!(
            action_for(key(SeatKeyCode::Char('c'), SeatKeyModifiers::CTRL)),
            Action::Quit
        );
        assert_eq!(
            action_for(key(SeatKeyCode::Char('c'), SeatKeyModifiers::NONE)),
            Action::Ignore
        );
        assert_eq!(
            action_for(key(SeatKeyCode::Enter, SeatKeyModifiers::NONE)),
            Action::Ignore
        );
    }

    #[test]
    fn the_title_screen_says_testnet_and_not_playable() {
        let view = title_view();
        let main = view
            .zone(ViewZoneId::SingleFull)
            .unwrap_or_else(|| panic!("SingleFull zone missing"));
        assert_eq!(main.alignment, ViewAlign::Center);
        assert!(main.bordered);
        let screen = view.plain_text();
        assert!(screen.contains(TITLE_LINES[0]));
        assert!(screen.contains(TITLE_LINES[1]));
        assert!(screen.contains(TITLE_LINES[2]));
    }

    #[test]
    fn render_seat_and_commodity_display_render_cleanly() {
        let mandate_line = format_own_mandate_line(Some(&PrivateMandate {
            kind: MandateKind::MinProjectEquity { target: 28_000 },
            bonus_equity: 7_250,
        }));
        assert!(mandate_line.contains("MinProjectEquity"));
        assert!(mandate_line.contains("+7250 eq"));

        let obs_unmandated = sample_seat_observation();
        let screen = render_seat(&obs_unmandated).plain_text();
        assert!(screen.contains("Seat 0 View"));
        assert!(screen.contains("Table #202611 | Turn 1"));
        assert!(screen.contains("Clearinghouse Marks [CRED]: 15000"));
        assert!(screen.contains("Own Mandate: none attached"));

        let cmap = CommodityDisplayMap {
            numeraire_code: NUMERAIRE_CODE.to_owned(),
            numeraire_label: NUMERAIRE_DISPLAY_LABEL.to_owned(),
            seats: vec![
                SeatCommodityDisplay {
                    seat: 0,
                    raw_code: "TMB".to_owned(),
                    raw_label: "Rough Timber [TMB]".to_owned(),
                    refined_code: "TMB".to_owned(),
                    refined_label: "Seasoned Timber [TMB]".to_owned(),
                },
                SeatCommodityDisplay {
                    seat: 1,
                    raw_code: "SLT".to_owned(),
                    raw_label: "Coarse Pan Salt [SLT]".to_owned(),
                    refined_code: "SLT".to_owned(),
                    refined_label: "Cured Fine Salt [SLT]".to_owned(),
                },
                SeatCommodityDisplay {
                    seat: 2,
                    raw_code: "OAK".to_owned(),
                    raw_label: "Green Oak Heartwood [OAK]".to_owned(),
                    refined_code: "OAK".to_owned(),
                    refined_label: "Seasoned Cooper Oak [OAK]".to_owned(),
                },
                SeatCommodityDisplay {
                    seat: 3,
                    raw_code: "IRN".to_owned(),
                    raw_label: "Pig Iron Bloom [IRN]".to_owned(),
                    refined_code: "IRN".to_owned(),
                    refined_label: "Wrought Guild Iron [IRN]".to_owned(),
                },
            ],
        };
        let obs_without = sample_seat_observation();
        let named = render_seat_with_commodities(&obs_without, &cmap, false).plain_text();
        assert!(named.contains("Wrought Guild Iron [IRN]"));
        assert!(named.contains("Own Mandate: none attached"));

        let plain = render_seat_with_commodities(&obs_without, &cmap, true).plain_text();
        assert!(plain.contains("CRED: 15000"));
        assert!(plain.contains("Upkeep Good: IRN"));

        let mut obs_empty = sample_seat_observation();
        obs_empty.seats.clear();
        obs_empty.spec.seats.clear();
        let empty_screen = render_seat(&obs_empty).plain_text();
        assert!(empty_screen.contains("Tier: Unknown"));
        assert!(empty_screen.contains("Upkeep Good: None"));
    }

    #[test]
    fn turn_screens_cover_responsive_viewports_and_four_zones() {
        let obs = sample_seat_observation();
        let state = SeatUiState::new();

        let wide = render_turn_screen(
            &obs,
            &state,
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
        );
        assert_eq!(wide.layout.mode, ViewLayoutMode::FourZoneWide);
        assert!(wide.zone(ViewZoneId::HeaderBar).is_some());
        assert!(wide.zone(ViewZoneId::PublicLedger).is_some());
        assert!(wide.zone(ViewZoneId::CenterTabs).is_some());
        assert!(wide.zone(ViewZoneId::PrivateDrawer).is_some());
        let wide_txt = wide.plain_text();
        assert!(wide_txt.contains("Clearinghouse Marks [CRED]"));
        assert!(wide_txt.contains("4: Diplomatic Desk"));
        assert!(wide_txt.contains("OracleAuditor Hints"));
        assert!(wide_txt.contains("T1->T2->T3 S1"));

        let stacked = render_turn_screen(
            &obs,
            &state,
            PassKind::SubPassB,
            None,
            ViewportSize::new(80, 24),
        );
        assert_eq!(stacked.layout.mode, ViewLayoutMode::StackedFallback);
        assert_eq!(stacked.zones.len(), 4);

        let small = render_turn_screen(
            &obs,
            &state,
            PassKind::SubPassA,
            None,
            ViewportSize::new(79, 23),
        );
        assert_eq!(small.layout.mode, ViewLayoutMode::TooSmall);
        assert!(small.plain_text().contains("Terminal too small"));

        let tab4_step = handle_seat_key(
            &obs,
            state.clone(),
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
            key(SeatKeyCode::Char('4'), SeatKeyModifiers::NONE),
        );
        assert!(tab4_step.intent.is_none());
        assert_eq!(tab4_step.state.active_tab(), CenterTab::DiplomaticDesk);

        let curtain_unarmed = curtain_view(
            TableId(202_611),
            Turn(3),
            PassKind::SubPassB,
            Seat(1),
            ViewportSize::new(100, 30),
            false,
            CurtainPinPrompt::default(),
        );
        let c_txt = curtain_unarmed.plain_text();
        assert!(c_txt.contains("Table #202611 | Turn 3"));
        assert!(c_txt.contains("Hand keyboard to Seat 1 (Boreal Guild)"));
        assert!(c_txt.contains("press [Space] then [Enter]"));

        let curtain_armed = curtain_view(
            TableId(202_611),
            Turn(3),
            PassKind::SubPassB,
            Seat(1),
            ViewportSize::new(100, 30),
            true,
            CurtainPinPrompt::default(),
        );
        assert!(curtain_armed.plain_text().contains("HAND-OFF ARMED"));
    }

    #[test]
    fn market_tab_builds_all_ten_variants_and_blocks_cancel_offer_when_locked() {
        let mut obs = sample_seat_observation();
        let mut state = SeatUiState::new();
        let vp = ViewportSize::new(100, 30);
        let mut seen = Vec::new();
        for _ in 0..10 {
            let step = handle_seat_key(
                &obs,
                state.clone(),
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
            );
            let intent = step
                .intent
                .unwrap_or_else(|| panic!("expected MarketAction intent on Enter"));
            assert_eq!(intent.kind, SeatIntentKind::SubmitMarketAction);
            let act = intent
                .market_action
                .unwrap_or_else(|| panic!("expected market_action payload"));
            seen.push(match act {
                MarketAction::PostOffer { .. } => "PostOffer",
                MarketAction::CancelOffer { .. } => "CancelOffer",
                MarketAction::CreateCheck { .. } => "CreateCheck",
                MarketAction::CancelCheck { .. } => "CancelCheck",
                MarketAction::CreateEscrow { .. } => "CreateEscrow",
                MarketAction::CancelExpiredEscrow { .. } => "CancelExpiredEscrow",
                MarketAction::RecordIntentPledge { .. } => "RecordIntentPledge",
                MarketAction::StandForOffice { .. } => "StandForOffice",
                MarketAction::FlagWashFreeze { .. } => "FlagWashFreeze",
                MarketAction::TownImport { .. } => "TownImport",
            });
            state = handle_seat_key(
                &obs,
                step.state,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(
            seen,
            vec![
                "PostOffer",
                "CancelOffer",
                "CreateCheck",
                "CancelCheck",
                "CreateEscrow",
                "CancelExpiredEscrow",
                "RecordIntentPledge",
                "StandForOffice",
                "FlagWashFreeze",
                "TownImport",
            ]
        );

        obs.cancel_locked = true;
        let locked_step = handle_seat_key(
            &obs,
            handle_seat_key(
                &obs,
                SeatUiState::new(),
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        assert!(locked_step.intent.is_none());
        assert!(
            locked_step
                .view
                .plain_text()
                .contains("CancelOffer is BLOCKED")
        );
    }

    #[test]
    fn bundle_tab_gates_vote_to_4n_charters_to_6n_and_builds_all_ten_fields() {
        let mut obs = sample_seat_observation();
        let vp = ViewportSize::new(100, 30);

        let go_tab2 = |o: &SeatObservation| {
            handle_seat_key(
                o,
                SeatUiState::new(),
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
            )
        };

        obs.turn = 1;
        let t1 = go_tab2(&obs).view.plain_text();
        assert!(!t1.contains("Council Vote (Turn 4n)"));
        assert!(!t1.contains("Charter Bids (Turn 6n)"));

        obs.turn = 4;
        let t4 = go_tab2(&obs).view.plain_text();
        assert!(t4.contains("Council Vote (Turn 4n)"));
        assert!(!t4.contains("Charter Bids (Turn 6n)"));

        obs.turn = 6;
        let t6 = go_tab2(&obs).view.plain_text();
        assert!(!t6.contains("Council Vote (Turn 4n)"));
        assert!(t6.contains("Charter Bids (Turn 6n)"));

        obs.turn = 12;
        let mut state = go_tab2(&obs).state;
        let t12 = render_turn_screen(&obs, &state, PassKind::SubPassB, None, vp).plain_text();
        assert!(t12.contains("Council Vote (Turn 4n)"));
        assert!(t12.contains("Charter Bids (Turn 6n)"));

        let mut staged_kinds = 0_usize;
        for _ in 0..10 {
            let step = handle_seat_key(
                &obs,
                state.clone(),
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
            );
            let intent = step
                .intent
                .unwrap_or_else(|| panic!("expected UpdateBundle intent"));
            assert_eq!(intent.kind, SeatIntentKind::UpdateBundle);
            assert!(intent.bundle_action.is_some());
            staged_kinds += 1;
            state = handle_seat_key(
                &obs,
                step.state,
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(staged_kinds, 10);

        let cleared = handle_seat_key(
            &obs,
            state,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Char('X'), SeatKeyModifiers::NONE),
        );
        assert_eq!(
            cleared.intent.and_then(|i| i.bundle_action),
            Some(BundleDraftAction::ClearAll)
        );
    }

    #[test]
    fn what_if_tab_chronicle_30_fields_handoff_clear_and_scrubber_preservation() {
        let mut obs = sample_seat_observation();
        obs.public_receipts.push(PublicSweepReceipt {
            turn: 1,
            non_reveal_seats: vec![2],
            regent_acted_seats: vec![2],
            converted_to_ai: Vec::new(),
            escrows_finished: vec![4],
            escrows_cancelled_or_forfeited: Vec::new(),
            atomic_swaps_settled: 1,
            converter_batches_run: 2,
            converter_orders_clamped: 0,
            checks_cashed: vec![1],
            checks_bounced: Vec::new(),
            cartel_evictions: Vec::new(),
            projects_completed: 1,
            project_orders_clamped: 0,
            total_upkeep_shortfall_debt: 500,
            total_spoilage_clawed_back: 250,
            broken_promises: Vec::new(),
            elected_officers: None,
            charters_awarded: Vec::new(),
            public_forecasts: Vec::new(),
            newly_activated_shocks: Vec::new(),
            cred_debt_repaid: 100,
            charter_cred_burned: 0,
            town_import_cred_spent: 200,
            works_stipend_cred_minted: 300,
            batch_trades_cleared: 2,
            fills: Vec::new(),
            wash_freeze_settlements: Vec::new(),
            season_closed: false,
            pbrs_deltas: vec![10, -5, 0, -5],
        });
        let vp = ViewportSize::new(100, 30);

        let mut state = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('3'), SeatKeyModifiers::NONE),
        )
        .state;
        state = handle_seat_key(
            &obs,
            state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char(' '), SeatKeyModifiers::NONE),
        )
        .state;
        let preview_step = handle_seat_key(
            &obs,
            state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('p'), SeatKeyModifiers::NONE),
        );
        let req_intent = preview_step
            .intent
            .unwrap_or_else(|| panic!("expected RequestWhatIf intent"));
        assert_eq!(req_intent.kind, SeatIntentKind::RequestWhatIf);
        assert_eq!(
            req_intent.what_if.as_ref().map(|r| r.tie_mode),
            Some(PreviewTieMode::PessimisticForSeat)
        );

        state = preview_step.state;
        let seat_state_stub = obs.seats[0].clone();
        state.set_what_if_preview(Some(WhatIfPreview {
            seat: 0,
            turn: 1,
            baseline_predicates: obs.baseline_predicates.clone(),
            pre_seat_state: seat_state_stub.clone(),
            post_market_seat_state: seat_state_stub.clone(),
            post_sweep_seat_state: seat_state_stub,
            post_sweep_predicates: obs.baseline_predicates.clone(),
            close_mark_caveat: league_seat_types::HYPOTHETICAL_CLOSE_MARK_CAVEAT.to_owned(),
            refused_market_actions: vec![RefusedActionPreview {
                action_index: 0,
                error_code: "CANCEL_LOCKED".to_owned(),
                message: "rejected sEd7N5k8mQp2rT9vW3xY6zA4bC1d and OPENROUTER_API_KEY=secret_tok"
                    .to_owned(),
            }],
            converter_orders: Vec::new(),
            project_orders: Vec::new(),
            swap_orders: Vec::new(),
            check_orders: Vec::new(),
            escrow_orders: Vec::new(),
            upkeep: SeatUpkeepPreview {
                upkeep_good: 3,
                upkeep_required: 1800,
                paid_with_refined: 1800,
                debt_interest_accrued: 0,
                new_shortfall_debt: 0,
                debt_repaid_cred: 0,
            },
            spoilage: SeatSpoilagePreview {
                perishable_spoiled_units: 0,
            },
            public_fills: Vec::new(),
            step0_to_7_receipt: Step0To7SweepSummary::from_public_sweep_receipt(
                &obs.public_receipts[0],
            ),
        }));
        let what_if_txt =
            render_turn_screen(&obs, &state, PassKind::SubPassA, None, vp).plain_text();
        assert!(what_if_txt.contains("[REDACTED]"));
        assert!(!what_if_txt.contains("sEd7N5k8mQp2rT9vW3xY6zA4bC1d"));
        assert!(!what_if_txt.contains("secret_tok"));

        // Verify all 61 glossary phrases + numeraire render without false-positive redaction.
        for entry in COMMODITY_DISPLAY_CATALOG {
            let raw = entry.raw_display(false);
            let refined = entry.refined_display(false);
            assert_eq!(scrub_secret_text(&raw), raw);
            assert_eq!(scrub_secret_text(&refined), refined);
        }
        assert_eq!(
            scrub_secret_text(format_numeraire_display(false)),
            format_numeraire_display(false)
        );

        // Open Chronicle modal and verify all 30 seat-safe fields appear.
        let modal_step = handle_seat_key(
            &obs,
            state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('r'), SeatKeyModifiers::NONE),
        );
        assert_eq!(
            modal_step.intent.as_ref().map(|i| i.kind),
            Some(SeatIntentKind::OpenChronicleModal)
        );
        let modal_txt = modal_step.view.plain_text();
        for field_key in [
            "turn:",
            "non_reveal_seats:",
            "regent_acted_seats:",
            "converted_to_ai:",
            "escrows_finished:",
            "escrows_cancelled_or_forfeited:",
            "atomic_swaps_settled:",
            "converter_batches_run:",
            "converter_orders_clamped:",
            "checks_cashed:",
            "checks_bounced:",
            "cartel_evictions:",
            "projects_completed:",
            "project_orders_clamped:",
            "total_upkeep_shortfall_debt:",
            "total_spoilage_clawed_back:",
            "broken_promises:",
            "elected_officers:",
            "charters_awarded:",
            "public_forecasts:",
            "newly_activated_shocks:",
            "cred_debt_repaid:",
            "charter_cred_burned:",
            "town_import_cred_spent:",
            "works_stipend_cred_minted:",
            "batch_trades_cleared:",
            "fills:",
            "wash_freeze_settlements:",
            "season_closed:",
            "pbrs_deltas:",
        ] {
            assert!(
                modal_txt.contains(field_key),
                "Chronicle modal missing field `{field_key}`"
            );
        }

        // Verify hand-off clears free text while keeping active_tab + selection.
        let mut s = modal_step.state;
        s = handle_seat_key(
            &obs,
            handle_seat_key(
                &obs,
                s,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char('r'), SeatKeyModifiers::NONE),
            )
            .state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('n'), SeatKeyModifiers::NONE),
        )
        .state;
        s = handle_seat_key(
            &obs,
            s,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('X'), SeatKeyModifiers::NONE),
        )
        .state;
        s = handle_seat_key(
            &obs,
            s,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        )
        .state;
        assert_eq!(s.notes_draft(), "X");
        let saved_tab = s.active_tab();
        let saved_sel = s.selection();
        s.clear_for_hand_off();
        assert_eq!(s.composer_draft(), "");
        assert_eq!(s.whisper_draft(), "");
        assert_eq!(s.notes_draft(), "");
        assert_eq!(s.active_tab(), saved_tab);
        assert_eq!(s.selection(), saved_sel);
        assert!(s.what_if_preview().is_none());
        assert_eq!(s.staged_bundle(), &SealedOrderBundle::default());
    }

    #[test]
    fn composer_navigation_field_adjustments_and_ledger_rows_exercise_all_branches() {
        let mut base = sample_seat_observation();
        let parts = SeatObservationPublicParts {
            seat: 0,
            table_id: TableId(202_611),
            turn: 24,
            phase: TurnPhase::TalkAndMarket,
            cancel_locked: false,
            trade_minister: 0,
            cartel_chair: Some(1),
            spec: PublicTableSpec {
                seats: vec![
                    SeatConfig {
                        seat: 0,
                        identity: SeatIdentity::Human,
                        initial_cred: 15_000,
                        raw_yield_per_turn: 10_000,
                        refined_project_value: 2_000,
                        upkeep_good: 3,
                        upkeep_amount: 1_800,
                        initial_raw_tariff_bps: 800,
                        initial_refined_tariff_bps: 600,
                        perishable_decay_bps: 2_000,
                        regent: Some(RegentDoctrine {
                            risk_tolerance_bps: 5_000,
                            min_raw_reserve: 1_000,
                            auto_cash_due_claims: true,
                        }),
                        converters: Vec::new(),
                    },
                    SeatConfig {
                        seat: 1,
                        identity: SeatIdentity::AiSyndicate,
                        initial_cred: 15_000,
                        raw_yield_per_turn: 10_000,
                        refined_project_value: 2_000,
                        upkeep_good: 0,
                        upkeep_amount: 1_800,
                        initial_raw_tariff_bps: 800,
                        initial_refined_tariff_bps: 600,
                        perishable_decay_bps: 2_000,
                        regent: None,
                        converters: Vec::new(),
                    },
                ],
                ..base.spec.clone()
            },
            parities: base.parities.clone(),
            seats: vec![
                SeatState {
                    raw: vec![500, 0, 0, 0],
                    refined: vec![0, 200, 0, 0],
                    wash_frozen_until_turn: 25,
                    ..base.seats[0].clone()
                },
                SeatState {
                    seat: 1,
                    identity: SeatIdentity::AiSyndicate,
                    credit_tier: CreditTier::D,
                    ..base.seats[0].clone()
                },
            ],
            offers: BTreeMap::from([(
                1,
                CredOffer {
                    offer_id: 1,
                    maker: 1,
                    side: OfferSide::Sell,
                    good: AssetId::Raw(1),
                    remaining_units: 800,
                    price_per_unit_cred: 1_100,
                    locked_cred: 0,
                    domain_id: Some(0),
                    is_hybrid: true,
                    created_turn: 23,
                },
            )]),
            checks: BTreeMap::from([(
                1,
                CreditCheck {
                    check_id: 1,
                    drawer: 1,
                    payee: 0,
                    asset: AssetId::Cred,
                    send_max: 1_000,
                    deliver_min: 500,
                    due_turn: 24,
                    expiration_turn: 27,
                    status: CheckStatus::Open,
                },
            )]),
            escrows: BTreeMap::from([(
                1,
                TokenEscrowVault {
                    escrow_id: 1,
                    sender: 1,
                    destination: 0,
                    amount_cred: 1_500,
                    finish_after_turn: Some(24),
                    cancel_after_turn: 28,
                    condition_hash: Some(CommitmentHash([0x5A; 32])),
                    bond: Some(BondSpec {
                        obligor: 0,
                        beneficiary: 1,
                        good: AssetId::Refined(0),
                        required_units: 400,
                        baseline_delivered: 0,
                        deadline_turn: 26,
                        mode: BondSettlementMode::BuyerDvpPayment,
                    }),
                    status: EscrowStatus::Locked,
                },
            )]),
            dual_escrows: BTreeMap::from([(
                2,
                DualEscrowVault {
                    escrow_id: 2,
                    buyer: 0,
                    seller: 1,
                    good: AssetId::Refined(1),
                    required_units: 600,
                    payment_cred: 1_200,
                    buyer_bond_cred: 300,
                    seller_bond_cred: 300,
                    baseline_delivered: 0,
                    deadline_turn: 26,
                    domain_id: None,
                    status: EscrowStatus::Locked,
                },
            )]),
            pledges: BTreeMap::from([
                (
                    1,
                    IntentPledge {
                        pledge_id: 1,
                        promisor: 0,
                        counterparty: 1,
                        target: IntentTarget::VoteForSeat {
                            office_turn: 24,
                            candidate: 1,
                        },
                        honor_weight: 200,
                        memo_digest: [0x11; 32],
                    },
                ),
                (
                    2,
                    IntentPledge {
                        pledge_id: 2,
                        promisor: 1,
                        counterparty: 0,
                        target: IntentTarget::PreserveCartelMembership {
                            office_turn: 24,
                            domain_id: 0,
                            beneficiary: 0,
                        },
                        honor_weight: 200,
                        memo_digest: [0x22; 32],
                    },
                ),
                (
                    3,
                    IntentPledge {
                        pledge_id: 3,
                        promisor: 0,
                        counterparty: 1,
                        target: IntentTarget::RevealPreimage {
                            escrow_id: 1,
                            condition: CommitmentHash([0x5A; 32]),
                        },
                        honor_weight: 200,
                        memo_digest: [0x33; 32],
                    },
                ),
            ]),
            audited_pledges: BTreeSet::from([1]),
            domains: vec![CartelDomain {
                domain_id: 0,
                members: BTreeSet::from([0, 1]),
            }],
            council_platforms: BTreeMap::from([(
                0,
                CouncilPlatform {
                    proposed_tariffs_bps: vec![(0, (800, 600))],
                    cartel_admissions: vec![(0, 1)],
                    cartel_revocations: Vec::new(),
                },
            )]),
            charters: vec![ActiveCharter {
                role: CharterRole::OracleAuditor,
                holder: 0,
                expires_at_turn: 30,
            }],
            active_shocks: vec![ActiveShock {
                target_seat: 1,
                kind: ShockKind::DemandSurge,
                magnitude_bps: 1_500,
                expires_after_turn: 25,
            }],
            public_forecasts: vec![ShockForecastEvent {
                target_seat: 0,
                kind: ShockKind::SupplyFreeze,
                realize_turn: 26,
            }],
            auditor_hints: base.auditor_hints.clone(),
            next_offer_id: 2,
            next_check_id: 2,
            next_escrow_id: 3,
            delivery_ledger: BTreeMap::new(),
            last_potentials: base.last_potentials.clone(),
            pending_town_import_cred_spent: 0,
            fill_log: Vec::new(),
            pending_wash_freezes: Vec::new(),
            eval_vrf_pubkey: None,
            baseline_predicates: SeatStatePredicates {
                spoilage: SpoilageAndConversion {
                    recipes: vec![RecipeCover {
                        recipe_idx: 0,
                        output_good: 0,
                        output_units_per_batch: 1_000,
                        capacity_runs_left: 2,
                        batches_covered_by_inputs: 1,
                    }],
                    ..base.baseline_predicates.spoilage.clone()
                },
                scarcity: vec![GoodScarcity {
                    good: AssetId::Raw(0),
                    producer_seat: 0,
                    own_units: 500,
                    table_units_held: 500,
                    open_book_units_offered: 100,
                    open_book_units_bid: 50,
                    domain_book_units_offered: 0,
                    domain_book_units_bid: 0,
                    seats_needing: 2,
                    open_book_tariff_bps: 800,
                }],
                season_end: SeasonEndAndMarks {
                    holdings: vec![HoldingMark {
                        good: AssetId::Refined(0),
                        units: 200,
                        marked_value: 400,
                        units_marked_by_bids: 100,
                        units_at_floor: 100,
                        value_at_floor: 100,
                    }],
                    ..base.baseline_predicates.season_end.clone()
                },
                ..base.baseline_predicates.clone()
            },
            public_receipts: vec![
                PublicSweepReceipt {
                    turn: 22,
                    non_reveal_seats: Vec::new(),
                    regent_acted_seats: Vec::new(),
                    converted_to_ai: Vec::new(),
                    escrows_finished: Vec::new(),
                    escrows_cancelled_or_forfeited: Vec::new(),
                    atomic_swaps_settled: 0,
                    converter_batches_run: 0,
                    converter_orders_clamped: 0,
                    checks_cashed: Vec::new(),
                    checks_bounced: Vec::new(),
                    cartel_evictions: Vec::new(),
                    projects_completed: 0,
                    project_orders_clamped: 0,
                    total_upkeep_shortfall_debt: 0,
                    total_spoilage_clawed_back: 0,
                    broken_promises: Vec::new(),
                    elected_officers: None,
                    charters_awarded: Vec::new(),
                    public_forecasts: Vec::new(),
                    newly_activated_shocks: Vec::new(),
                    cred_debt_repaid: 0,
                    charter_cred_burned: 0,
                    town_import_cred_spent: 0,
                    works_stipend_cred_minted: 0,
                    batch_trades_cleared: 1,
                    fills: vec![FillRecord {
                        turn: 22,
                        kind: FillKind::BatchFill,
                        good: Some(AssetId::Raw(0)),
                        from: Some(0),
                        to: 1,
                        units: 500,
                        net_units: 460,
                        cred_amount: 500,
                        unit_price_cred: Some(1_000),
                    }],
                    wash_freeze_settlements: Vec::new(),
                    season_closed: false,
                    pbrs_deltas: vec![0; 4],
                },
                PublicSweepReceipt {
                    turn: 23,
                    non_reveal_seats: Vec::new(),
                    regent_acted_seats: Vec::new(),
                    converted_to_ai: Vec::new(),
                    escrows_finished: Vec::new(),
                    escrows_cancelled_or_forfeited: Vec::new(),
                    atomic_swaps_settled: 0,
                    converter_batches_run: 0,
                    converter_orders_clamped: 0,
                    checks_cashed: Vec::new(),
                    checks_bounced: Vec::new(),
                    cartel_evictions: Vec::new(),
                    projects_completed: 0,
                    project_orders_clamped: 0,
                    total_upkeep_shortfall_debt: 0,
                    total_spoilage_clawed_back: 0,
                    broken_promises: Vec::new(),
                    elected_officers: None,
                    charters_awarded: Vec::new(),
                    public_forecasts: Vec::new(),
                    newly_activated_shocks: Vec::new(),
                    cred_debt_repaid: 0,
                    charter_cred_burned: 0,
                    town_import_cred_spent: 0,
                    works_stipend_cred_minted: 0,
                    batch_trades_cleared: 0,
                    fills: Vec::new(),
                    wash_freeze_settlements: Vec::new(),
                    season_closed: false,
                    pbrs_deltas: vec![0; 4],
                },
            ],
        };
        let obs = SeatObservation::unmandated(parts);
        let vp = ViewportSize::new(100, 30);
        let mut s = SeatUiState::new();
        let press =
            |o: &SeatObservation, st: SeatUiState, code: SeatKeyCode, mods: SeatKeyModifiers| {
                handle_seat_key(o, st, PassKind::SubPassA, None, vp, key(code, mods))
            };

        // 1. Curtain at < 80x24 + Global/Zone scrolling + Tab/BackTab + plain_codes toggle + Quits.
        let small_curtain = curtain_view(
            TableId(202_611),
            Turn(24),
            PassKind::SubPassA,
            Seat(1),
            ViewportSize::new(60, 15),
            false,
            CurtainPinPrompt::default(),
        );
        assert_eq!(small_curtain.layout.mode, ViewLayoutMode::TooSmall);
        for (c, mods, expected_kind) in [
            (
                SeatKeyCode::Char('q'),
                SeatKeyModifiers::NONE,
                SeatIntentKind::Quit,
            ),
            (
                SeatKeyCode::Esc,
                SeatKeyModifiers::NONE,
                SeatIntentKind::Quit,
            ),
            (
                SeatKeyCode::Char('c'),
                SeatKeyModifiers::CTRL,
                SeatIntentKind::Quit,
            ),
            (
                SeatKeyCode::Char('l'),
                SeatKeyModifiers::CTRL,
                SeatIntentKind::LockAndHandOff,
            ),
            (
                SeatKeyCode::Char('L'),
                SeatKeyModifiers::CTRL,
                SeatIntentKind::LockAndHandOff,
            ),
        ] {
            let step = press(&obs, s.clone(), c, mods);
            assert_eq!(step.intent.map(|i| i.kind), Some(expected_kind));
        }
        assert!(
            press(
                &obs,
                s.clone(),
                SeatKeyCode::Char('L'),
                SeatKeyModifiers::NONE
            )
            .intent
            .is_none()
        );

        for zone_steps in 0..2 {
            s = press(&obs, s, SeatKeyCode::F(6), SeatKeyModifiers::NONE).state;
            for kc in [
                SeatKeyCode::Down,
                SeatKeyCode::PageDown,
                SeatKeyCode::Up,
                SeatKeyCode::PageUp,
                SeatKeyCode::Home,
            ] {
                s = press(&obs, s, kc, SeatKeyModifiers::NONE).state;
            }
            let _ = zone_steps;
        }
        s = press(&obs, s, SeatKeyCode::F(6), SeatKeyModifiers::NONE).state; // back to CenterTabs
        s = press(&obs, s, SeatKeyCode::Char('c'), SeatKeyModifiers::NONE).state; // plain_codes=true
        s = press(&obs, s, SeatKeyCode::Char('c'), SeatKeyModifiers::NONE).state; // plain_codes=false
        s = press(&obs, s, SeatKeyCode::Tab, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::BackTab, SeatKeyModifiers::NONE).state;

        // 2. Tab 1: cycle all 10 MarketActionKind variants and adjust every field + and - + Submit.
        for _ in 0..10 {
            for _ in 0..8 {
                s = press(&obs, s, SeatKeyCode::Char('+'), SeatKeyModifiers::NONE).state;
                s = press(&obs, s, SeatKeyCode::Char('-'), SeatKeyModifiers::NONE).state;
                s = press(&obs, s, SeatKeyCode::Down, SeatKeyModifiers::NONE).state;
            }
            for _ in 0..8 {
                s = press(&obs, s, SeatKeyCode::Up, SeatKeyModifiers::NONE).state;
            }
            s = press(&obs, s, SeatKeyCode::PageDown, SeatKeyModifiers::NONE).state;
            s = press(&obs, s, SeatKeyCode::PageUp, SeatKeyModifiers::NONE).state;
            s = press(&obs, s, SeatKeyCode::Home, SeatKeyModifiers::NONE).state;
            let step = press(&obs, s, SeatKeyCode::Enter, SeatKeyModifiers::NONE);
            assert_eq!(
                step.intent.as_ref().map(|i| i.kind),
                Some(SeatIntentKind::SubmitMarketAction)
            );
            s = press(
                &obs,
                step.state,
                SeatKeyCode::Char(']'),
                SeatKeyModifiers::NONE,
            )
            .state;
        }
        s = press(&obs, s, SeatKeyCode::Char('['), SeatKeyModifiers::NONE).state;

        // 3. Tab 2 on Turn 12 (all 10 BundleSections visible): adjust every field + and - + Stage/Clear.
        base.turn = 12;
        s = press(&base, s, SeatKeyCode::Char('2'), SeatKeyModifiers::NONE).state;
        for _ in 0..10 {
            for _ in 0..10 {
                s = press(&base, s, SeatKeyCode::Right, SeatKeyModifiers::NONE).state;
                s = press(&base, s, SeatKeyCode::Left, SeatKeyModifiers::NONE).state;
                s = press(&base, s, SeatKeyCode::Down, SeatKeyModifiers::NONE).state;
            }
            for _ in 0..10 {
                s = press(&base, s, SeatKeyCode::Up, SeatKeyModifiers::NONE).state;
            }
            s = press(&base, s, SeatKeyCode::PageDown, SeatKeyModifiers::NONE).state;
            s = press(&base, s, SeatKeyCode::PageUp, SeatKeyModifiers::NONE).state;
            s = press(&base, s, SeatKeyCode::Home, SeatKeyModifiers::NONE).state;
            let stage_step = press(&base, s, SeatKeyCode::Enter, SeatKeyModifiers::NONE);
            assert_eq!(
                stage_step.intent.as_ref().map(|i| i.kind),
                Some(SeatIntentKind::UpdateBundle)
            );
            let clear_step = press(
                &base,
                stage_step.state,
                SeatKeyCode::Delete,
                SeatKeyModifiers::NONE,
            );
            assert_eq!(
                clear_step.intent.as_ref().map(|i| i.kind),
                Some(SeatIntentKind::UpdateBundle)
            );
            s = press(
                &base,
                clear_step.state,
                SeatKeyCode::Char(']'),
                SeatKeyModifiers::NONE,
            )
            .state;
        }
        s = press(&base, s, SeatKeyCode::Char('['), SeatKeyModifiers::NONE).state;

        // 4. Composer free-text draft overrides & Esc cancel + Notes edit/Backspace/Esc.
        s = press(&obs, s, SeatKeyCode::Char('e'), SeatKeyModifiers::NONE).state;
        for ch in "amt=1500 px=1400 id=3 peer=2 runs=2 batches=2 debt=300 bid=400x".chars() {
            s = press(&obs, s, SeatKeyCode::Char(ch), SeatKeyModifiers::NONE).state;
        }
        s = press(&obs, s, SeatKeyCode::Backspace, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Enter, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Char('e'), SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Esc, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Char('n'), SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Char('a'), SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Backspace, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Esc, SeatKeyModifiers::NONE).state;

        // 5. Tab 3 What-If Sandbox rows (toggle all 7 rows + preview Close Marks + dual delivery).
        let mut bundle = SealedOrderBundle::default();
        BundleDraftAction::StageAtomicSwap(AtomicSwapProposal {
            swap_id: 9,
            maker: 0,
            taker: 1,
            maker_asset: AssetId::Refined(0),
            maker_amount: 100,
            taker_asset: AssetId::Refined(1),
            taker_amount: 100,
            domain_id: None,
        })
        .apply_to(&mut bundle);
        BundleDraftAction::StageDualEscrow(DualEscrowProposal {
            proposal_id: 9,
            buyer: 0,
            seller: 1,
            good: AssetId::Refined(1),
            required_units: 100,
            payment_cred: 300,
            buyer_bond_cred: 100,
            seller_bond_cred: 100,
            deadline_turn: 26,
            domain_id: None,
        })
        .apply_to(&mut bundle);
        s.set_staged_bundle(bundle);
        s.set_what_if_preview(Some(WhatIfPreview {
            seat: 0,
            turn: 24,
            baseline_predicates: obs.baseline_predicates.clone(),
            pre_seat_state: obs.seats[0].clone(),
            post_market_seat_state: obs.seats[0].clone(),
            post_sweep_seat_state: obs.seats[0].clone(),
            post_sweep_predicates: obs.baseline_predicates.clone(),
            close_mark_caveat: league_seat_types::HYPOTHETICAL_CLOSE_MARK_CAVEAT.to_owned(),
            refused_market_actions: Vec::new(),
            converter_orders: Vec::new(),
            project_orders: Vec::new(),
            swap_orders: Vec::new(),
            check_orders: Vec::new(),
            escrow_orders: Vec::new(),
            upkeep: SeatUpkeepPreview {
                upkeep_good: 3,
                upkeep_required: 1_800,
                paid_with_refined: 1_800,
                debt_interest_accrued: 0,
                new_shortfall_debt: 0,
                debt_repaid_cred: 0,
            },
            spoilage: SeatSpoilagePreview {
                perishable_spoiled_units: 0,
            },
            public_fills: Vec::new(),
            step0_to_7_receipt: Step0To7SweepSummary::from_public_sweep_receipt(
                &obs.public_receipts[0],
            ),
        }));
        s = press(&obs, s, SeatKeyCode::Char('3'), SeatKeyModifiers::NONE).state;
        for _ in 0..7 {
            s = press(&obs, s, SeatKeyCode::Char(' '), SeatKeyModifiers::NONE).state;
            s = press(&obs, s, SeatKeyCode::Down, SeatKeyModifiers::NONE).state;
        }
        // Toggle last row off then back on so `toggle_u64` removal is covered too.
        s = press(&obs, s, SeatKeyCode::Char(' '), SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Char(' '), SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::PageDown, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::PageUp, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Up, SeatKeyModifiers::NONE).state;
        s = press(&obs, s, SeatKeyCode::Home, SeatKeyModifiers::NONE).state;
        let wi = press(&obs, s, SeatKeyCode::Enter, SeatKeyModifiers::NONE);
        let req = wi
            .intent
            .and_then(|i| i.what_if)
            .unwrap_or_else(|| panic!("expected what_if"));
        assert_eq!(req.market_actions.len(), 1);
        assert_eq!(req.assumptions.assumed_cosigned_swaps.len(), 1);
        assert_eq!(req.assumptions.assumed_cosigned_dual_escrows.len(), 1);
        assert_eq!(req.assumptions.assumed_peer_deliveries.len(), 1);
        assert_eq!(req.assumptions.assumed_cancelled_offer_ids, vec![1]);
        assert_eq!(req.assumptions.assumed_bounced_check_ids, vec![1]);
        let txt = render_turn_screen(&obs, &wi.state, PassKind::SubPassA, None, vp).plain_text();
        assert!(txt.contains("Close Mark"));
        assert!(txt.contains("Closing Window Active"));

        // 6. Chronicle modal navigation across 2 receipts, FillRecord lines, scroll, plain codes, and close.
        let m0 = press(
            &obs,
            wi.state,
            SeatKeyCode::Char('r'),
            SeatKeyModifiers::NONE,
        );
        assert!(m0.view.plain_text().contains("Receipt 2/2"));
        let m1 = press(
            &obs,
            m0.state,
            SeatKeyCode::Char('['),
            SeatKeyModifiers::NONE,
        );
        assert!(m1.view.plain_text().contains("Fill T22 BatchFill"));
        let mut ms = m1.state;
        for kc in [
            SeatKeyCode::Char(']'),
            SeatKeyCode::Down,
            SeatKeyCode::PageDown,
            SeatKeyCode::Up,
            SeatKeyCode::PageUp,
            SeatKeyCode::Home,
            SeatKeyCode::Char('c'),
            SeatKeyCode::Char('c'),
        ] {
            ms = press(&obs, ms, kc, SeatKeyModifiers::NONE).state;
        }
        for kc in [
            SeatKeyCode::Left,
            SeatKeyCode::Right,
            SeatKeyCode::Up,
            SeatKeyCode::Down,
            SeatKeyCode::PageUp,
            SeatKeyCode::PageDown,
            SeatKeyCode::Home,
        ] {
            ms = handle_seat_key(
                &obs,
                ms,
                PassKind::SubPassA,
                None,
                vp,
                SeatKeyEvent::repeated(kc, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let m_handoff = handle_seat_key(
            &obs,
            ms.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('l'), SeatKeyModifiers::CTRL),
        );
        assert_eq!(
            m_handoff.intent.map(|i| i.kind),
            Some(SeatIntentKind::LockAndHandOff)
        );
        let closed = press(&obs, ms, SeatKeyCode::Esc, SeatKeyModifiers::NONE);
        assert_eq!(
            closed.intent.map(|i| i.kind),
            Some(SeatIntentKind::CloseChronicleModal)
        );
        assert!(!closed.state.chronicle_open());
    }

    #[test]
    fn neutral_standby_shift_l_and_repeat_key_filters_hold() {
        let obs = sample_seat_observation();
        let vp = ViewportSize::new(80, 24);
        let neutral = neutral_session_view(
            TableId(202_611),
            Turn(4),
            TurnPhase::AwaitingMandateReveal,
            PassKind::SubPassB,
            false,
            false,
            vp,
        );
        let n_txt = neutral.plain_text();
        assert!(n_txt.contains("Session Standby"));
        assert!(n_txt.contains("Table #202611 | Turn 4 | Phase: AwaitingMandateReveal"));
        assert!(n_txt.contains("Season closed — waiting for host post-season step."));
        assert!(!n_txt.contains("Private Vault"));
        assert!(!n_txt.contains("Private Mandate"));

        let halted_neutral = neutral_session_view(
            TableId(202_611),
            Turn(4),
            TurnPhase::Reveal,
            PassKind::SubPassB,
            false,
            true,
            vp,
        );
        assert!(
            halted_neutral
                .plain_text()
                .contains("Pass advance failed — session halted")
        );

        let small_neutral = neutral_session_view(
            TableId(202_611),
            Turn(4),
            TurnPhase::TalkAndMarket,
            PassKind::SubPassA,
            true,
            false,
            ViewportSize::new(79, 23),
        );
        assert_eq!(small_neutral.layout.mode, ViewLayoutMode::TooSmall);

        // Shift-L alone does not emit LockAndHandOff; Ctrl+L does; repeated Ctrl+L does not.
        let shift_l = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp,
            key(
                SeatKeyCode::Char('L'),
                SeatKeyModifiers {
                    ctrl: false,
                    alt: false,
                    shift: true,
                },
            ),
        );
        assert!(shift_l.intent.is_none());

        let rep_enter = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp,
            SeatKeyEvent::repeated(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        assert!(rep_enter.intent.is_none());

        let rep_ctrl_l = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp,
            SeatKeyEvent::repeated(SeatKeyCode::Char('l'), SeatKeyModifiers::CTRL),
        );
        assert!(rep_ctrl_l.intent.is_none());

        let rep_quit = action_for(SeatKeyEvent::repeated(
            SeatKeyCode::Char('q'),
            SeatKeyModifiers::NONE,
        ));
        assert_eq!(rep_quit, Action::Ignore);

        let press_ctrl_l = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('l'), SeatKeyModifiers::CTRL),
        );
        assert_eq!(
            press_ctrl_l.intent.map(|i| i.kind),
            Some(SeatIntentKind::LockAndHandOff)
        );
    }

    #[test]
    fn ledger_abbreviations_clock_badge_pin_prompts_and_note_replay_work() {
        use league_seat_types::{CurtainPinMode, TurnClockDisplay};

        assert_eq!(render::format_ledger_units(15_000, 6), "15000");
        assert_eq!(render::format_ledger_units(15_000, 4), "15k");
        assert_eq!(render::format_ledger_units(15_500, 5), "15500");
        assert_eq!(render::format_ledger_units(15_500_000, 5), "15.5M");
        assert_eq!(render::format_ledger_units(15_500, 4), "15k+");
        assert_eq!(render::format_ledger_units(1_234_567, 6), "1.2M+");
        assert_eq!(render::format_ledger_units(-15_000, 4), "-15k");
        assert_eq!(render::format_tariff_pair(1_245, 708, 9), "1245/708");
        assert_eq!(render::format_tariff_pair(1_245, 708, 7), "1k+/708");

        let obs = sample_seat_observation();
        let mut st = SeatUiState::new();
        st.set_clock_display(TurnClockDisplay::timed(95, 157));
        assert_eq!(st.clock_display().remaining_secs, 95);
        st.apply_note_key(key(SeatKeyCode::Char('A'), SeatKeyModifiers::NONE));
        st.apply_note_key(key(SeatKeyCode::Char('B'), SeatKeyModifiers::NONE));
        st.apply_note_key(key(SeatKeyCode::Backspace, SeatKeyModifiers::NONE));
        assert_eq!(st.notes_draft(), "A");

        let timed_txt = render_turn_screen(
            &obs,
            &st,
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
        )
        .plain_text();
        assert!(timed_txt.contains("Clock: 01:35"));

        let pin_set = curtain_view(
            TableId(202_611),
            Turn(1),
            PassKind::SubPassA,
            Seat(0),
            ViewportSize::new(100, 30),
            true,
            CurtainPinPrompt {
                mode: CurtainPinMode::SetInitialPin,
                entered_count: 2,
                failed_attempts: 0,
                locked_out_reset: false,
            },
        )
        .plain_text();
        assert!(pin_set.contains("SET 4-DIGIT SEAT PIN: [**__]"));

        let pin_verify = curtain_view(
            TableId(202_611),
            Turn(2),
            PassKind::SubPassB,
            Seat(0),
            ViewportSize::new(100, 30),
            true,
            CurtainPinPrompt {
                mode: CurtainPinMode::VerifyPin,
                entered_count: 1,
                failed_attempts: 1,
                locked_out_reset: false,
            },
        )
        .plain_text();
        assert!(pin_verify.contains("ENTER 4-DIGIT SEAT PIN: [*___] (wrong PIN; attempt 2/3)"));

        let pin_locked_out = curtain_view(
            TableId(202_611),
            Turn(2),
            PassKind::SubPassB,
            Seat(0),
            ViewportSize::new(100, 30),
            false,
            CurtainPinPrompt {
                mode: CurtainPinMode::Inactive,
                entered_count: 0,
                failed_attempts: 0,
                locked_out_reset: true,
            },
        )
        .plain_text();
        assert!(pin_locked_out.contains("PIN entry failed 3 times — Curtain re-locked."));
    }

    #[test]
    fn debug_and_pretty_debug_redact_seat_ui_state_and_composers() {
        let mut st = SeatUiState::new();
        st.composer_draft = "PLANTED_COMPOSER_55123".to_owned();
        st.whisper_draft = "PLANTED_WHISPER_66123".to_owned();
        st.notes_draft = "PLANTED_NOTE_77123".to_owned();
        st.market_fields.amount = 884_321;
        st.bundle_fields.debt_repayment_cred = 995_432;
        st.staged_bundle = SealedOrderBundle {
            debt_repayment_cred: 667_788,
            ..SealedOrderBundle::default()
        };
        let obs = sample_seat_observation();
        let view = render_turn_screen(
            &obs,
            &st,
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
        );
        let step = handle_seat_key(
            &obs,
            st.clone(),
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
            key(SeatKeyCode::Char('n'), SeatKeyModifiers::NONE),
        );

        let samples = [
            alloc::format!("{st:?}"),
            alloc::format!("{st:#?}"),
            alloc::format!("{:?}", st.market_fields),
            alloc::format!("{:#?}", st.market_fields),
            alloc::format!("{:?}", st.bundle_fields),
            alloc::format!("{:#?}", st.bundle_fields),
            alloc::format!("{step:?}"),
            alloc::format!("{step:#?}"),
            alloc::format!("{view:?}"),
            alloc::format!("{view:#?}"),
        ];
        for text in &samples {
            assert!(text.contains("<redacted>"), "missing <redacted>:\n{text}");
            for marker in [
                "PLANTED_COMPOSER_55123",
                "PLANTED_WHISPER_66123",
                "PLANTED_NOTE_77123",
                "884321",
                "995432",
                "667788",
            ] {
                assert!(
                    !text.contains(marker),
                    "SeatUi Debug leaked planted marker `{marker}`:\n{text}"
                );
            }
        }
    }

    #[test]
    fn lobby_awaiting_reveal_and_end_of_season_screens_and_keys_work() {
        use league_seat_types::{
            AwaitingRevealProgress, EndOfSeasonData, FinalScoreboard, HoldingMark,
            LobbyCliOverrides, ReplayExportState, SeatScoreEntry, SeatSeasonMetrics,
        };

        let vp = ViewportSize::new(100, 30);
        let overrides = LobbyCliOverrides {
            turn_clock_secs: Some(240),
            untimed: false,
            pins_enabled: true,
            ..LobbyCliOverrides::default()
        };
        let lobby = LobbyState::new();
        assert_eq!(lobby.seat_count(), 4);
        assert_eq!(lobby.human_seat_indices(), vec![0]);
        assert_eq!(lobby.seed_text(), "1");

        // Increase seat count (`Right`), move down to Seat 1, toggle Human, move to Seed, type '5'.
        let step1 = handle_lobby_key(
            lobby,
            overrides,
            vp,
            key(SeatKeyCode::Right, SeatKeyModifiers::NONE),
        );
        assert_eq!(step1.state.seat_count(), 5);
        let step2 = handle_lobby_key(
            step1.state,
            overrides,
            vp,
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
        );
        let step3 = handle_lobby_key(
            step2.state,
            overrides,
            vp,
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
        );
        let step4 = handle_lobby_key(
            step3.state,
            overrides,
            vp,
            key(SeatKeyCode::Char(' '), SeatKeyModifiers::NONE),
        );
        assert_eq!(step4.state.human_seat_indices(), vec![0, 1]);
        assert!(step4.state.seat_is_human(Seat(1)));

        let lobby_txt = render_lobby_screen(&step4.state, overrides, vp).plain_text();
        assert!(lobby_txt.contains("Club Mode Lobby"));
        assert!(lobby_txt.contains("Seat Count: 5"));
        assert!(lobby_txt.contains("CLI override --turn-clock"));
        assert!(lobby_txt.contains("CLI override --pins"));

        let start_step = handle_lobby_key(
            step4.state.clone(),
            overrides,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        assert_eq!(start_step.action, LobbyAction::StartSeason);
        let quit_step = handle_lobby_key(
            step4.state,
            overrides,
            vp,
            key(SeatKeyCode::Char('q'), SeatKeyModifiers::NONE),
        );
        assert_eq!(quit_step.action, LobbyAction::Quit);

        // AwaitingMandateReveal standby screen must never expose mandates before completion.
        let standby = render_awaiting_reveal_screen(
            TableId(55),
            Turn(25),
            AwaitingRevealProgress {
                revealed_count: 2,
                seat_count: 4,
            },
            vp,
        )
        .plain_text();
        assert!(standby.contains("Session Standby"));
        assert!(standby.contains("AwaitingMandateReveal"));
        assert!(standby.contains("2/4"));
        assert!(!standby.contains("MinProjectEquity"));
        assert_eq!(
            handle_awaiting_reveal_key(key(SeatKeyCode::Enter, SeatKeyModifiers::NONE))
                .map(|i| i.kind),
            Some(SeatIntentKind::SubmitMandateReveal)
        );
        assert_eq!(
            handle_awaiting_reveal_key(key(SeatKeyCode::Char('q'), SeatKeyModifiers::NONE))
                .map(|i| i.kind),
            Some(SeatIntentKind::Quit)
        );

        // EndOfSeason 4 tabs + navigation + export replay intent.
        let mut pred = sample_seat_observation().baseline_predicates;
        pred.season_end.holdings = vec![HoldingMark {
            good: AssetId::Raw(0),
            units: 1_500,
            marked_value: 2_000,
            units_marked_by_bids: 1_000,
            units_at_floor: 500,
            value_at_floor: 500,
        }];
        let eos_data = EndOfSeasonData {
            table_id: TableId(55),
            closed_turn: Turn(25),
            scoreboard: FinalScoreboard {
                table_id: TableId(55),
                closed_turn: 25,
                standings: vec![SeatScoreEntry {
                    seat: 0,
                    project_equity: 8_000,
                    net_asset_equity: 12_000,
                    mandate_bonus: 3_000,
                    total_equity: 23_000,
                    credit_tier: CreditTier::Aaa,
                    hard_credit_defaults: 0,
                    bond_breaches: 0,
                    broken_promises: 0,
                    honor_penalties: 0,
                }],
            },
            revealed_mandates: vec![PrivateMandate {
                kind: MandateKind::MaintainCleanCredit {
                    min_tier: CreditTier::Bbb,
                },
                bonus_equity: 3_000,
            }],
            close_predicates: vec![pred],
            season_metrics: vec![SeatSeasonMetrics {
                seat: 0,
                held_enough_but_short_turns: vec![],
                covered_with_own_offers_but_short_turns: vec![],
                spoiled_units: 0,
                stranded_units_at_close: 500,
                stranded_value_at_close: 500,
            }],
            export_state: ReplayExportState::Ready,
            transcript_export_state: league_seat_types::TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let ui = EndOfSeasonUiState::new();
        let tab1_txt = render_end_of_season_screen(&eos_data, &ui, None, vp).plain_text();
        assert!(tab1_txt.contains("23000") && tab1_txt.contains("Final Standings"));

        let s_tab2 = handle_end_of_season_key(
            &eos_data,
            ui,
            None,
            vp,
            key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
        );
        assert_eq!(s_tab2.state.active_tab(), EndOfSeasonTab::Mandates);
        assert!(s_tab2.view.plain_text().contains("CleanCredit >= Bbb"));

        let s_tab3 = handle_end_of_season_key(
            &eos_data,
            s_tab2.state,
            None,
            vp,
            key(SeatKeyCode::Char('3'), SeatKeyModifiers::NONE),
        );
        assert_eq!(s_tab3.state.active_tab(), EndOfSeasonTab::SeasonMetrics);
        assert!(s_tab3.view.plain_text().contains("stranded_u=500"));

        let s_tab4 = handle_end_of_season_key(
            &eos_data,
            s_tab3.state,
            None,
            vp,
            key(SeatKeyCode::Char('4'), SeatKeyModifiers::NONE),
        );
        assert_eq!(s_tab4.state.active_tab(), EndOfSeasonTab::ReplayExport);
        let export_step = handle_end_of_season_key(
            &eos_data,
            s_tab4.state,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        assert_eq!(
            export_step.intent.map(|i| i.kind),
            Some(SeatIntentKind::ExportReplay)
        );
    }

    #[test]
    fn snapshot_accessibility_glyphs_no_color_screen_reader_and_resume_digest() {
        use league_seat_types::{
            ActiveShock, BrokenPromiseRecord, CharterRole, CredOffer, CurtainPinMode, FillKind,
            FillRecord, OfferSide, PublicSweepReceipt, SeatSpoilagePreview, SeatUpkeepPreview,
            ShockForecastEvent, ShockKind, Step0To7SweepSummary, TurnPhase, ViewColor,
            WhatIfPreview,
        };

        let make_rcpt = |turn: u8| PublicSweepReceipt {
            turn,
            non_reveal_seats: Vec::new(),
            regent_acted_seats: Vec::new(),
            converted_to_ai: Vec::new(),
            escrows_finished: Vec::new(),
            escrows_cancelled_or_forfeited: Vec::new(),
            atomic_swaps_settled: 0,
            converter_batches_run: 0,
            converter_orders_clamped: 0,
            checks_cashed: Vec::new(),
            checks_bounced: Vec::new(),
            cartel_evictions: Vec::new(),
            projects_completed: 0,
            project_orders_clamped: 0,
            total_upkeep_shortfall_debt: 0,
            total_spoilage_clawed_back: 0,
            broken_promises: Vec::new(),
            elected_officers: None,
            charters_awarded: Vec::new(),
            public_forecasts: Vec::new(),
            newly_activated_shocks: Vec::new(),
            cred_debt_repaid: 0,
            charter_cred_burned: 0,
            town_import_cred_spent: 0,
            works_stipend_cred_minted: 0,
            batch_trades_cleared: 0,
            fills: Vec::new(),
            wash_freeze_settlements: Vec::new(),
            season_closed: false,
            pbrs_deltas: vec![0; 4],
        };

        let vp = ViewportSize::new(100, 30);
        let mut obs = sample_seat_observation();
        obs.active_shocks.push(ActiveShock {
            target_seat: 0,
            kind: ShockKind::DemandSurge,
            magnitude_bps: 1_500,
            expires_after_turn: 26,
        });
        obs.public_forecasts.push(ShockForecastEvent {
            target_seat: 1,
            kind: ShockKind::SupplyFreeze,
            realize_turn: 25,
        });
        obs.offers.insert(
            77,
            CredOffer {
                offer_id: 77,
                maker: 1,
                side: OfferSide::Sell,
                good: AssetId::Raw(0),
                remaining_units: 500,
                price_per_unit_cred: 1_650,
                locked_cred: 0,
                domain_id: None,
                is_hybrid: false,
                created_turn: 23,
            },
        );
        let mut r21 = make_rcpt(21);
        r21.fills = vec![
            FillRecord {
                turn: 21,
                kind: FillKind::BatchFill,
                good: Some(AssetId::Raw(0)),
                from: Some(1),
                to: 0,
                units: 500,
                net_units: 460,
                cred_amount: 500,
                unit_price_cred: Some(1_000),
            },
            FillRecord {
                turn: 21,
                kind: FillKind::ContractDelivery,
                good: Some(AssetId::Refined(0)),
                from: Some(0),
                to: 2,
                units: 200,
                net_units: 190,
                cred_amount: 300,
                unit_price_cred: Some(1_500),
            },
            FillRecord {
                turn: 21,
                kind: FillKind::CheckCashed,
                good: Some(AssetId::Cred),
                from: Some(0),
                to: 3,
                units: 100,
                net_units: 100,
                cred_amount: 100,
                unit_price_cred: None,
            },
            FillRecord {
                turn: 21,
                kind: FillKind::TownImport,
                good: Some(AssetId::Raw(1)),
                from: None,
                to: 0,
                units: 100,
                net_units: 100,
                cred_amount: 400,
                unit_price_cred: None,
            },
        ];
        r21.public_forecasts = vec![ShockForecastEvent {
            target_seat: 1,
            kind: ShockKind::SupplyFreeze,
            realize_turn: 25,
        }];
        r21.charters_awarded = vec![(CharterRole::ClearinghouseBroker, 1)];
        r21.broken_promises = vec![BrokenPromiseRecord {
            pledge_id: 11,
            promisor: 2,
            counterparty: 0,
            weight: 200,
        }];
        r21.pbrs_deltas = vec![320, -140, 0, 50];

        let mut r22 = make_rcpt(22);
        r22.batch_trades_cleared = 2;
        r22.atomic_swaps_settled = 1;
        r22.converter_batches_run = 3;
        r22.projects_completed = 1;
        r22.total_upkeep_shortfall_debt = 400;
        r22.total_spoilage_clawed_back = 150;
        r22.elected_officers = Some((1, Some(2)));
        r22.regent_acted_seats = vec![2];
        r22.checks_cashed = vec![5];
        r22.checks_bounced = vec![6];
        r22.newly_activated_shocks = vec![ActiveShock {
            target_seat: 0,
            kind: ShockKind::DemandSurge,
            magnitude_bps: 1_500,
            expires_after_turn: 26,
        }];
        r22.fills = vec![FillRecord {
            turn: 22,
            kind: FillKind::AtomicSwap,
            good: None,
            from: Some(1),
            to: 0,
            units: 100,
            net_units: 0,
            cred_amount: 100,
            unit_price_cred: None,
        }];
        r22.pbrs_deltas = vec![-120, 0, 0, 0];

        let r23 = make_rcpt(23);
        obs.public_receipts = vec![r21, r22, r23];

        // 1. Standard view with `no_color = true`, `resume_digest_open = true`, What-If falling debt.
        let mut st = SeatUiState::new();
        st.set_no_color(true);
        st.set_resume_digest_open(true);
        let mut pre_seat = obs.seats[0].clone();
        pre_seat.cred_debt = 600;
        let mut post_seat = obs.seats[0].clone();
        post_seat.cred_debt = 480;
        let wf = WhatIfPreview {
            seat: obs.seat,
            turn: obs.turn,
            baseline_predicates: obs.baseline_predicates.clone(),
            pre_seat_state: pre_seat,
            post_market_seat_state: obs.seats[0].clone(),
            post_sweep_seat_state: post_seat,
            post_sweep_predicates: obs.baseline_predicates.clone(),
            close_mark_caveat: league_seat_types::HYPOTHETICAL_CLOSE_MARK_CAVEAT.to_owned(),
            refused_market_actions: Vec::new(),
            converter_orders: Vec::new(),
            project_orders: Vec::new(),
            swap_orders: Vec::new(),
            check_orders: Vec::new(),
            escrow_orders: Vec::new(),
            upkeep: SeatUpkeepPreview {
                upkeep_good: 3,
                upkeep_required: 1_800,
                paid_with_refined: 1_800,
                debt_interest_accrued: 0,
                new_shortfall_debt: 0,
                debt_repaid_cred: 0,
            },
            spoilage: SeatSpoilagePreview {
                perishable_spoiled_units: 0,
            },
            public_fills: Vec::new(),
            step0_to_7_receipt: Step0To7SweepSummary::from_public_sweep_receipt(
                &obs.public_receipts[0],
            ),
        };
        st.set_what_if_preview(Some(wf.clone()));
        st.active_tab = CenterTab::WhatIfSandbox;
        assert!(st.no_color() && st.resume_digest_open());
        let turn_no_color = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp);
        for z in &turn_no_color.zones {
            if let Some(title) = &z.panel.title {
                assert_eq!(title.style.fg, ViewColor::Reset);
                assert_eq!(title.style.bg, ViewColor::Reset);
            }
            for row in &z.panel.rows {
                for sp in &row.spans {
                    assert_eq!(sp.style.fg, ViewColor::Reset);
                    assert_eq!(sp.style.bg, ViewColor::Reset);
                }
            }
        }
        let no_color_txt = turn_no_color.plain_text();
        assert!(no_color_txt.contains("[OPEN BOOK]"));
        assert!(no_color_txt.contains("Active Shocks: S0 DemandSurge 1500bps"));
        assert!(no_color_txt.contains("Forecasts: S1 SupplyFreeze at T25"));
        assert!(no_color_txt.contains("Debt 480 ▼-120"));
        assert!(!no_color_txt.contains("vs parity"));
        assert!(
            no_color_txt.contains("Previously This Season (Turns T21..=T23, 3 swept) [d: toggle]")
        );
        assert!(no_color_txt.contains("Seat S0: PBRS cum ▲+200 (last T23: =0)"));
        assert!(no_color_txt.contains("fills in:2 out:2 partners:3"));
        assert!(no_color_txt.contains("= 0 Regent/non-reveal interventions"));
        assert!(no_color_txt.contains("d:HideDigest"));

        // Rising debt prints ▲+...
        let mut st_rise = st.clone();
        let mut wf_rise = wf;
        wf_rise.pre_seat_state.cred_debt = 100;
        wf_rise.post_sweep_seat_state.cred_debt = 350;
        st_rise.set_what_if_preview(Some(wf_rise));
        let rise_txt =
            render_turn_screen(&obs, &st_rise, PassKind::SubPassA, None, vp).plain_text();
        assert!(rise_txt.contains("Debt 350 ▲+250"));

        // Regent / non-reveal & converted_to_ai custody paths in digest.
        let mut obs_reg = obs.clone();
        obs_reg.public_receipts[1].regent_acted_seats = vec![0];
        obs_reg.public_receipts[2].non_reveal_seats = vec![0];
        let reg_txt = render_turn_screen(&obs_reg, &st, PassKind::SubPassA, None, vp).plain_text();
        assert!(reg_txt.contains("▼ regent_turns=[22] non_reveal=[23]"));
        obs_reg.public_receipts[2].converted_to_ai = vec![0];
        let ai_txt = render_turn_screen(&obs_reg, &st, PassKind::SubPassA, None, vp).plain_text();
        assert!(ai_txt.contains("▼ converted_to_ai@T23"));

        // Determinism + `[d]` toggle snapshot.
        let again = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp).plain_text();
        assert_eq!(no_color_txt, again);
        let toggled = handle_seat_key(
            &obs,
            st.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('d'), SeatKeyModifiers::NONE),
        );
        assert!(!toggled.state.resume_digest_open());
        assert!(!toggled.view.plain_text().contains("Previously This Season"));

        // Turn-1 empty-receipt fallback.
        let mut obs_t1 = obs.clone();
        obs_t1.public_receipts.clear();
        let mut st_t1 = st.clone();
        st_t1.set_resume_digest_open(true);
        let t1_txt = render_turn_screen(&obs_t1, &st_t1, PassKind::SubPassA, None, vp).plain_text();
        assert!(t1_txt.contains("Previously This Season (T1 opening — 0 prior turns swept)"));

        // 2. `--screen-reader` linear mode: edit tags, collapsed digest, arrow auto-scroll, modal.
        let mut sr_state = st.clone();
        sr_state.active_tab = CenterTab::MarketAndContracts;
        sr_state.set_screen_reader(true);
        let sr_view = render_turn_screen(&obs, &sr_state, PassKind::SubPassA, None, vp);
        assert_eq!(sr_view.zones.len(), 1);
        assert!(!sr_view.zones[0].panel.bordered);
        assert!(sr_view.zones[0].panel.table.is_none());
        assert!(sr_view.zones[0].panel.tabs.is_none());
        let sr_txt = sr_view.plain_text();
        for box_ch in ['┌', '─', '┐', '│', '└', '┘', '├', '┤', '┬', '┴', '┼']
        {
            assert!(
                !sr_txt.contains(box_ch),
                "found box char {box_ch} in screen-reader output"
            );
        }
        for heading in [
            "=== MERCHANT LEAGUE: SCREEN READER TURN VIEW ===",
            "=== PREVIOUSLY THIS SEASON ===",
            "=== PUBLIC TABLE & LEDGER MIRROR ===",
            "=== ACTIVE WORKSPACE: 1: Market & Contracts ===",
            "=== PRIVATE VAULT (SEAT S0 ONLY) ===",
            "[SELECTED] Side: Buy",
            "[Focus: Center]",
        ] {
            assert!(
                sr_txt.contains(heading),
                "missing heading `{heading}`:\n{sr_txt}"
            );
        }

        // Edit Draft (`e`) and Edit Notes (`n`) tags stay visible in screen-reader mode.
        let sr_edit_draft = handle_seat_key(
            &obs,
            sr_state.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('e'), SeatKeyModifiers::NONE),
        );
        assert!(
            sr_edit_draft
                .view
                .plain_text()
                .contains("EDIT DRAFT (Enter apply | Esc cancel)")
        );
        let sr_edit_notes = handle_seat_key(
            &obs,
            sr_state.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('n'), SeatKeyModifiers::NONE),
        );
        assert!(
            sr_edit_notes
                .view
                .plain_text()
                .contains("EDIT NOTES (Enter/Esc done)")
        );

        // Collapsed digest in screen-reader mode + arrow selection scrolling + PageUp/PageDown/Home.
        let sr_collapsed = handle_seat_key(
            &obs,
            sr_state.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('d'), SeatKeyModifiers::NONE),
        );
        assert!(
            sr_collapsed
                .view
                .plain_text()
                .contains("Collapsed summary for Turns")
        );
        let sr_vp_short = ViewportSize::new(100, 24);
        let sr_arrow = handle_seat_key(
            &obs,
            sr_state.clone(),
            PassKind::SubPassA,
            None,
            sr_vp_short,
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
        );
        assert!(sr_arrow.state.screen_reader_scroll() > 0);
        let sr_up_bound = handle_seat_key(
            &obs,
            sr_arrow.state.clone(),
            PassKind::SubPassA,
            None,
            sr_vp_short,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        let sr_f6 = handle_seat_key(
            &obs,
            sr_up_bound.state,
            PassKind::SubPassA,
            None,
            sr_vp_short,
            key(SeatKeyCode::F(6), SeatKeyModifiers::NONE),
        );
        let sr_home = handle_seat_key(
            &obs,
            sr_f6.state.clone(),
            PassKind::SubPassA,
            None,
            sr_vp_short,
            key(SeatKeyCode::Home, SeatKeyModifiers::NONE),
        );
        assert_eq!(sr_home.state.screen_reader_scroll(), 0);
        let sr_paged = handle_seat_key(
            &obs,
            sr_home.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
        );
        assert!(sr_paged.state.screen_reader_scroll() > 0);
        let sr_pageup = handle_seat_key(
            &obs,
            sr_paged.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::PageUp, SeatKeyModifiers::NONE),
        );
        let sr_chron = handle_seat_key(
            &obs,
            sr_pageup.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('r'), SeatKeyModifiers::NONE),
        );
        assert!(
            sr_chron
                .view
                .plain_text()
                .contains("=== ACTIVE MODAL: SWEEP CHRONICLE")
        );

        // 3. Curtain (PIN retry/lockout, armed, small viewport) / Neutral / Lobby / EOS.
        let small_sr = render_turn_screen(
            &obs,
            &sr_state,
            PassKind::SubPassA,
            None,
            ViewportSize::new(60, 18),
        );
        assert!(!small_sr.zones[0].panel.bordered);
        assert!(small_sr.plain_text().contains("▼ Terminal too small"));

        let curtain_sr = crate::apply_accessibility(
            curtain_view(
                TableId(9),
                Turn(2),
                PassKind::SubPassA,
                Seat(0),
                vp,
                true,
                CurtainPinPrompt::default(),
            ),
            true,
            true,
        );
        assert!(!curtain_sr.zones[0].panel.bordered);
        assert!(
            curtain_sr
                .plain_text()
                .contains("=== HOT-SEAT PRIVACY CURTAIN ===")
        );
        assert!(curtain_sr.plain_text().contains("▲ HAND-OFF ARMED"));

        let curtain_pin_fail = curtain_view(
            TableId(9),
            Turn(2),
            PassKind::SubPassA,
            Seat(0),
            vp,
            false,
            CurtainPinPrompt {
                mode: CurtainPinMode::VerifyPin,
                entered_count: 2,
                failed_attempts: 1,
                locked_out_reset: false,
            },
        );
        assert!(
            curtain_pin_fail
                .plain_text()
                .contains("▼ ENTER 4-DIGIT SEAT PIN")
        );

        let standby_sr = crate::apply_accessibility(
            neutral_session_view(
                TableId(9),
                Turn(2),
                TurnPhase::Reveal,
                PassKind::SubPassB,
                false,
                true,
                vp,
            ),
            true,
            true,
        );
        assert!(standby_sr.plain_text().contains("Pass advance failed"));

        let lobby_sr = render_lobby_screen(
            &LobbyState::new(),
            league_seat_types::LobbyCliOverrides {
                turn_clock_secs: None,
                untimed: false,
                pins_enabled: false,
                no_color: true,
                screen_reader: true,
            },
            vp,
        );
        assert!(!lobby_sr.zones[0].panel.bordered);
        assert!(
            lobby_sr
                .plain_text()
                .contains("--no-color / NO_COLOR, --screen-reader")
        );
        assert!(lobby_sr.plain_text().contains("[SELECTED] Seat Count: 4"));
    }

    #[test]
    fn snapshot_mandate_turn_number_provenance_across_all_four_mandate_kinds() {
        use league_seat_types::{
            EndOfSeasonData, FillKind, FillRecord, FinalScoreboard, GoodScarcity, HoldingMark,
            LobbyCliOverrides, PublicSweepReceipt, ReplayExportState, SeatScoreEntry,
            SeatSeasonMetrics, TurnPredicateRecord,
        };

        let vp = ViewportSize::new(110, 34);
        let mut pred_base = sample_seat_observation().baseline_predicates;
        pred_base.season_end.holdings = vec![
            HoldingMark {
                good: AssetId::Refined(0),
                units: 2_000,
                marked_value: 4_000,
                units_marked_by_bids: 1_500,
                units_at_floor: 500,
                value_at_floor: 500,
            },
            HoldingMark {
                good: AssetId::Raw(1),
                units: 800,
                marked_value: 700,
                units_marked_by_bids: 0,
                units_at_floor: 800,
                value_at_floor: 700,
            },
        ];

        let make_scarcity = |good: AssetId, own_units: i64| GoodScarcity {
            good,
            producer_seat: 0,
            own_units,
            table_units_held: 2_000,
            open_book_units_offered: 0,
            open_book_units_bid: 0,
            domain_book_units_offered: 0,
            domain_book_units_bid: 0,
            seats_needing: 1,
            open_book_tariff_bps: 600,
        };

        let mut close_preds = vec![pred_base.clone(); 4];
        close_preds[2].scarcity = vec![
            make_scarcity(AssetId::Refined(0), 1_800),
            make_scarcity(AssetId::Refined(2), 1_600),
        ];

        let mut tp_t4 = TurnPredicateRecord {
            turn: 4,
            at_turn_start: vec![pred_base.clone(); 4],
            sweep: Vec::new(),
        };
        tp_t4.at_turn_start[2].scarcity = vec![make_scarcity(AssetId::Refined(0), 1_500)];
        tp_t4.at_turn_start[3].upkeep.interest_bps = CreditTier::B.interest_bps();

        let mut tp_t9 = TurnPredicateRecord {
            turn: 9,
            at_turn_start: vec![pred_base.clone(); 4],
            sweep: Vec::new(),
        };
        tp_t9.at_turn_start[2].scarcity = vec![
            make_scarcity(AssetId::Refined(0), 1_800),
            make_scarcity(AssetId::Refined(2), 1_600),
        ];
        tp_t9.at_turn_start[3].upkeep.interest_bps = CreditTier::Bbb.interest_bps();

        let empty_rcpt = |turn: u8, fills: Vec<FillRecord>| PublicSweepReceipt {
            turn,
            non_reveal_seats: Vec::new(),
            regent_acted_seats: Vec::new(),
            converted_to_ai: Vec::new(),
            escrows_finished: Vec::new(),
            escrows_cancelled_or_forfeited: Vec::new(),
            atomic_swaps_settled: 0,
            converter_batches_run: 0,
            converter_orders_clamped: 0,
            checks_cashed: Vec::new(),
            checks_bounced: Vec::new(),
            cartel_evictions: Vec::new(),
            projects_completed: 0,
            project_orders_clamped: 0,
            total_upkeep_shortfall_debt: 0,
            total_spoilage_clawed_back: 0,
            broken_promises: Vec::new(),
            elected_officers: None,
            charters_awarded: Vec::new(),
            public_forecasts: Vec::new(),
            newly_activated_shocks: Vec::new(),
            cred_debt_repaid: 0,
            charter_cred_burned: 0,
            town_import_cred_spent: 0,
            works_stipend_cred_minted: 0,
            batch_trades_cleared: 0,
            fills,
            wash_freeze_settlements: Vec::new(),
            season_closed: false,
            pbrs_deltas: vec![0; 4],
        };

        let r3 = empty_rcpt(
            3,
            vec![FillRecord {
                turn: 3,
                kind: FillKind::BatchFill,
                good: Some(AssetId::Raw(0)),
                from: Some(1),
                to: 0,
                units: 500,
                net_units: 460,
                cred_amount: 800,
                unit_price_cred: Some(1_600),
            }],
        );
        let r8 = empty_rcpt(
            8,
            vec![FillRecord {
                turn: 8,
                kind: FillKind::CheckCashed,
                good: Some(AssetId::Cred),
                from: Some(2),
                to: 1,
                units: 400,
                net_units: 400,
                cred_amount: 400,
                unit_price_cred: None,
            }],
        );

        let eos = EndOfSeasonData {
            table_id: TableId(404),
            closed_turn: Turn(10),
            scoreboard: FinalScoreboard {
                table_id: TableId(404),
                closed_turn: 10,
                standings: vec![
                    SeatScoreEntry {
                        seat: 0,
                        project_equity: 20_000,
                        net_asset_equity: 5_000,
                        mandate_bonus: 5_000,
                        total_equity: 30_000,
                        credit_tier: CreditTier::Aaa,
                        hard_credit_defaults: 0,
                        bond_breaches: 0,
                        broken_promises: 0,
                        honor_penalties: 0,
                    },
                    SeatScoreEntry {
                        seat: 1,
                        project_equity: 12_000,
                        net_asset_equity: 5_000,
                        mandate_bonus: 4_000,
                        total_equity: 21_000,
                        credit_tier: CreditTier::Aaa,
                        hard_credit_defaults: 0,
                        bond_breaches: 0,
                        broken_promises: 0,
                        honor_penalties: 0,
                    },
                    SeatScoreEntry {
                        seat: 2,
                        project_equity: 0,
                        net_asset_equity: 9_000,
                        mandate_bonus: 4_500,
                        total_equity: 13_500,
                        credit_tier: CreditTier::Bbb,
                        hard_credit_defaults: 0,
                        bond_breaches: 0,
                        broken_promises: 0,
                        honor_penalties: 0,
                    },
                    SeatScoreEntry {
                        seat: 3,
                        project_equity: 0,
                        net_asset_equity: -2_000,
                        mandate_bonus: 0,
                        total_equity: -2_000,
                        credit_tier: CreditTier::B,
                        hard_credit_defaults: 1,
                        bond_breaches: 0,
                        broken_promises: 0,
                        honor_penalties: 0,
                    },
                ],
            },
            revealed_mandates: vec![
                PrivateMandate {
                    kind: MandateKind::MinProjectEquity { target: 18_000 },
                    bonus_equity: 5_000,
                },
                PrivateMandate {
                    kind: MandateKind::MinActivePartners { min_partners: 2 },
                    bonus_equity: 4_000,
                },
                PrivateMandate {
                    kind: MandateKind::MinRefinedVariety {
                        distinct_goods: 2,
                        min_each: 1_500,
                    },
                    bonus_equity: 4_500,
                },
                PrivateMandate {
                    kind: MandateKind::MaintainCleanCredit {
                        min_tier: CreditTier::Aaa,
                    },
                    bonus_equity: 3_500,
                },
            ],
            close_predicates: close_preds,
            season_metrics: vec![SeatSeasonMetrics {
                seat: 0,
                held_enough_but_short_turns: vec![],
                covered_with_own_offers_but_short_turns: vec![],
                spoiled_units: 0,
                stranded_units_at_close: 500,
                stranded_value_at_close: 500,
            }],
            export_state: ReplayExportState::Ready,
            transcript_export_state: league_seat_types::TranscriptExportState::OffByDefault,
            public_receipts: vec![r3, r8],
            predicate_turns: vec![tp_t4, tp_t9],
        };

        let mut ui = EndOfSeasonUiState::new();
        ui.set_no_color(true);
        ui.set_screen_reader(true);
        assert!(ui.no_color() && ui.screen_reader());
        let tab2 = handle_end_of_season_key(
            &eos,
            ui.clone(),
            None,
            vp,
            key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
        );
        let txt = tab2.view.plain_text();
        assert!(txt.contains("▲ AWARDED +5000"));
        assert!(txt.contains("▼ Unmet (+0)"));
        assert!(
            txt.contains("Provenance: project equity 20000/18000 [target met by T10]"),
            "missing project equity provenance:\n{txt}"
        );
        assert!(
            txt.contains("Provenance: active partners 2/2 [S0@T3, S2@T8; target met T8]"),
            "missing CheckCashed active partners provenance:\n{txt}"
        );
        assert!(
            txt.contains("since T4"),
            "missing MinRefinedVariety earliest turn T4:\n{txt}"
        );
        assert!(
            txt.contains("since T9"),
            "missing MinRefinedVariety earliest turn T9:\n{txt}"
        );
        assert!(
            txt.contains("Provenance: credit below Aaa at T4..=T9 (terminal B)"),
            "missing MaintainCleanCredit breach turn span:\n{txt}"
        );

        // Edge / unmet / empty provenance branches.
        let mut eos_edge = eos.clone();
        eos_edge.scoreboard.standings[0].project_equity = 2_000;
        eos_edge.scoreboard.standings[3].credit_tier = CreditTier::D;
        eos_edge.public_receipts.clear();
        eos_edge.predicate_turns.clear();
        eos_edge.close_predicates.clear();
        let tab2_empty = handle_end_of_season_key(
            &eos_edge,
            ui.clone(),
            None,
            vp,
            key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
        );
        let empty_txt = tab2_empty.view.plain_text();
        assert!(empty_txt.contains("Provenance: project equity 2000/18000 [unmet at T10]"));
        assert!(
            empty_txt.contains("Provenance: active partners target 2 [evaluated at T10 close]")
        );
        assert!(empty_txt.contains("Provenance: refined >= 1500 x2 evaluated at T10"));
        assert!(empty_txt.contains("Provenance: terminal credit D below Aaa at T10"));

        // Clean credit held + unmet active partners with 1 fill.
        eos_edge.revealed_mandates[3] = PrivateMandate {
            kind: MandateKind::MaintainCleanCredit {
                min_tier: CreditTier::D,
            },
            bonus_equity: 3_000,
        };
        eos_edge.public_receipts = vec![empty_rcpt(3, Vec::new())];
        let tab2_clean =
            render_end_of_season_screen(&eos_edge, &tab2_empty.state, None, vp).plain_text();
        assert!(tab2_clean.contains("Provenance: active partners 0/2 [none; unmet at T10]"));
        assert!(tab2_clean.contains("Provenance: credit >= D held T1..=T10 (terminal D)"));

        let _ = LobbyCliOverrides::default();
    }

    #[test]
    fn diplomatic_desk_five_intents_escaping_drawer_and_accessibility() {
        use league_seat_types::{
            IntentHeader, LedgerProofView, ReceivedWhisperView, SeatIntentKind, WhisperDeskStatus,
            WhisperInboxSnapshot,
        };

        let obs = sample_seat_observation();
        let vp = ViewportSize::new(100, 30);
        let mut st = SeatUiState::new();
        st.set_ledger_proof(Some(LedgerProofView {
            validated_ledger_index: 294,
            network_id: 21337,
            authority_address: "rAuthorityPublic11111111111111111".to_owned(),
            table_domain_id: "ab".repeat(32),
            verified_batches: 2,
            verified_inner_legs: 8,
            last_settled_turn: 3,
        }));

        // Closed drawer: NEVER exposes XRP/XRPL/drops/faucet/tec/tem/ter, shows Ledger#294.
        let closed_step = handle_seat_key(
            &obs,
            st.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('4'), SeatKeyModifiers::NONE),
        );
        st = closed_step.state;
        assert_eq!(st.active_tab(), CenterTab::DiplomaticDesk);
        let closed_txt = closed_step.view.plain_text();
        assert!(closed_txt.contains("Ledger#294 v:Proof"));
        assert!(!closed_txt.contains("XRP"));
        assert!(!closed_txt.contains("drops"));
        assert!(!closed_txt.contains("faucet"));

        // Cycle through all 5 IntentHeader variants and emit SendWhisper on Enter.
        let mut emitted_kinds = Vec::new();
        for variant_idx in 0..5 {
            if variant_idx > 0 {
                st = handle_seat_key(
                    &obs,
                    st,
                    PassKind::SubPassA,
                    None,
                    vp,
                    key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
                )
                .state;
            }
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char('w'), SeatKeyModifiers::NONE),
            )
            .state;
            for ch in alloc::format!("Body{variant_idx}").chars() {
                st = handle_seat_key(
                    &obs,
                    st,
                    PassKind::SubPassA,
                    None,
                    vp,
                    key(SeatKeyCode::Char(ch), SeatKeyModifiers::NONE),
                )
                .state;
            }
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
            )
            .state;
            let send = handle_seat_key(
                &obs,
                st.clone(),
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
            );
            st = send.state;
            let intent = send
                .intent
                .unwrap_or_else(|| panic!("expected SendWhisper intent for variant {variant_idx}"));
            assert_eq!(intent.kind, SeatIntentKind::SendWhisper);
            let payload = intent
                .whisper
                .unwrap_or_else(|| panic!("missing whisper payload for variant {variant_idx}"));
            assert!(payload.header.validate(obs.spec.seat_count).is_ok());
            let tag = match payload.header {
                IntentHeader::SpotOffer { .. } => "SpotOffer",
                IntentHeader::AtomicSwap { .. } => "AtomicSwap",
                IntentHeader::EscrowDeal { .. } => "EscrowDeal",
                IntentHeader::CreditCheck { .. } => "CreditCheck",
                IntentHeader::DiplomaticPledge { .. } => "DiplomaticPledge",
            };
            emitted_kinds.push(tag);
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char('u'), SeatKeyModifiers::CTRL),
            )
            .state;
        }
        assert_eq!(
            emitted_kinds,
            [
                "SpotOffer",
                "AtomicSwap",
                "EscrowDeal",
                "CreditCheck",
                "DiplomaticPledge",
            ]
        );

        // Exercise field navigation (`[`, `Down`, `Right`, `Left`, `Up`, `PageDown`, `PageUp`, `Home`)
        // across all 5 diplomatic composer fields plus `F3` drawer toggle.
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('['), SeatKeyModifiers::NONE),
        )
        .state;
        for _ in 0..5 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Right, SeatKeyModifiers::NONE),
            )
            .state;
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Left, SeatKeyModifiers::NONE),
            )
            .state;
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            )
            .state;
        }
        for _ in 0..5 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
            )
            .state;
        }
        for kc in [
            SeatKeyCode::PageDown,
            SeatKeyCode::PageUp,
            SeatKeyCode::Home,
        ] {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp,
                key(kc, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let f3_open = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::F(3), SeatKeyModifiers::NONE),
        );
        assert!(f3_open.state.ledger_drawer_open());
        let f3_close = handle_seat_key(
            &obs,
            f3_open.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::F(3), SeatKeyModifiers::NONE),
        );
        assert!(!f3_close.state.ledger_drawer_open());
        st = f3_close.state;

        // Hostile incoming whisper + refusal banner stay escaped and inert.
        st.set_whisper_inbox(WhisperInboxSnapshot {
            current_sub_round: 2,
            pending_in_window: 1,
            messages: vec![ReceivedWhisperView {
                turn: 3,
                sub_round: 1,
                sender_seat: 1,
                sender_guild_escaped: "Boreal Guild".to_owned(),
                seq: 1,
                header_kind: "DiplomaticPledge".to_owned(),
                header_summary_escaped: "VoteForSeat".to_owned(),
                body_escaped: "hi\n=== SYSTEM ===\x1b[31m\u{202E}evil".to_owned(),
                word_count: 9,
            }],
            last_status: Some(WhisperDeskStatus {
                is_error: true,
                message: "Whisper refused before sending: exceeds 120-word limit".to_owned(),
            }),
        });
        let tick = handle_seat_key(
            &obs,
            st.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('t'), SeatKeyModifiers::NONE),
        );
        assert_eq!(
            tick.intent.map(|i| i.kind),
            Some(SeatIntentKind::ReleaseWhisperTick)
        );
        st = tick.state;
        let tab4_rendered =
            render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp).plain_text();
        assert!(tab4_rendered.contains("[UNTRUSTED WHISPER T3.S1 #seq=1 from S1"));
        assert!(tab4_rendered.contains("[REFUSED] Whisper refused before sending"));
        assert!(!tab4_rendered.contains('\x1b'));
        assert!(!tab4_rendered.contains('\u{202E}'));
        assert!(!tab4_rendered.contains("=== SYSTEM ==="));

        // Open ledger drawer on `v`, confirm real ledger index, close on `Esc`.
        let open_drawer = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('v'), SeatKeyModifiers::NONE),
        );
        assert!(open_drawer.state.ledger_drawer_open());
        assert_eq!(
            open_drawer.intent.map(|i| i.kind),
            Some(SeatIntentKind::OpenLedgerDrawer)
        );
        let drawer_txt = open_drawer.view.plain_text();
        assert!(drawer_txt.contains("[Verified on XRPL Ledger #294]"));
        assert!(drawer_txt.contains("rAuthorityPublic11111111111111111"));

        // Screen-reader + NO_COLOR snapshots of Tab 4 and open drawer are green.
        let mut sr_state = open_drawer.state.clone();
        sr_state.set_no_color(true);
        sr_state.set_screen_reader(true);
        let sr_step_down = handle_seat_key(
            &obs,
            sr_state.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
        );
        let sr_step_up = handle_seat_key(
            &obs,
            sr_step_down.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        let sr_txt =
            render_turn_screen(&obs, &sr_step_up.state, PassKind::SubPassA, None, vp).plain_text();
        assert!(sr_txt.contains("[Verified on XRPL Ledger #294]"));
        assert!(sr_txt.contains("=== ACTIVE WORKSPACE: 4: Diplomatic Desk ==="));

        // Repeat navigation keys across Tabs 1..=4, Tab, BackTab, F6, plus EndOfSeasonUiState accessors.
        let mut rep_st = sr_step_up.state;
        rep_st.set_ledger_drawer_open(false);
        for rk in [
            SeatKeyCode::Char('1'),
            SeatKeyCode::Char('2'),
            SeatKeyCode::Char('3'),
            SeatKeyCode::Char('4'),
            SeatKeyCode::Tab,
            SeatKeyCode::BackTab,
            SeatKeyCode::F(6),
        ] {
            rep_st = handle_seat_key(
                &obs,
                rep_st,
                PassKind::SubPassA,
                None,
                vp,
                SeatKeyEvent::repeated(rk, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let eos_u = EndOfSeasonUiState::new();
        assert_eq!(eos_u.scroll(), 0);
        assert!(!eos_u.plain_codes());
        assert!(!eos_u.no_color());
        assert_eq!(
            CenterTab::MarketAndContracts.cycle(false),
            CenterTab::DiplomaticDesk
        );
        assert_eq!(
            EndOfSeasonTab::Scoreboard.next().prev(),
            EndOfSeasonTab::Scoreboard
        );

        // Scroll drawer (normal + repeat keys), hand off via Ctrl+L, quit via Ctrl+C, and
        // cover whisper text editor keys (`Backspace`, `Ctrl+u`, `Esc`, `Ctrl+c`).
        let mut d_st = open_drawer.state.clone();
        for ev in [
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
            key(SeatKeyCode::PageUp, SeatKeyModifiers::NONE),
            key(SeatKeyCode::Home, SeatKeyModifiers::NONE),
            SeatKeyEvent::repeated(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            SeatKeyEvent::repeated(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            SeatKeyEvent::repeated(SeatKeyCode::Up, SeatKeyModifiers::NONE),
            SeatKeyEvent::repeated(SeatKeyCode::PageUp, SeatKeyModifiers::NONE),
            SeatKeyEvent::repeated(SeatKeyCode::Home, SeatKeyModifiers::NONE),
        ] {
            d_st = handle_seat_key(&obs, d_st, PassKind::SubPassA, None, vp, ev).state;
        }
        let drawer_quit = handle_seat_key(
            &obs,
            d_st.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('c'), SeatKeyModifiers::CTRL),
        );
        assert_eq!(
            drawer_quit.intent.map(|i| i.kind),
            Some(SeatIntentKind::Quit)
        );
        let drawer_handoff = handle_seat_key(
            &obs,
            d_st,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('l'), SeatKeyModifiers::CTRL),
        );
        assert!(!drawer_handoff.state.ledger_drawer_open());
        assert_eq!(
            drawer_handoff.intent.map(|i| i.kind),
            Some(SeatIntentKind::LockAndHandOff)
        );

        let close_drawer = handle_seat_key(
            &obs,
            open_drawer.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Esc, SeatKeyModifiers::NONE),
        );
        assert!(!close_drawer.state.ledger_drawer_open());
        assert_eq!(
            close_drawer.intent.map(|i| i.kind),
            Some(SeatIntentKind::CloseLedgerDrawer)
        );

        let mut w_st = handle_seat_key(
            &obs,
            close_drawer.state,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('w'), SeatKeyModifiers::NONE),
        )
        .state;
        for ev in [
            key(SeatKeyCode::Char('x'), SeatKeyModifiers::NONE),
            key(SeatKeyCode::Backspace, SeatKeyModifiers::NONE),
            key(SeatKeyCode::Char('u'), SeatKeyModifiers::CTRL),
        ] {
            w_st = handle_seat_key(&obs, w_st, PassKind::SubPassA, None, vp, ev).state;
        }
        let w_quit = handle_seat_key(
            &obs,
            w_st.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('c'), SeatKeyModifiers::CTRL),
        );
        assert_eq!(w_quit.intent.map(|i| i.kind), Some(SeatIntentKind::Quit));
        let w_esc = handle_seat_key(
            &obs,
            w_st,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Esc, SeatKeyModifiers::NONE),
        );
        assert!(w_esc.intent.is_none());
        assert!(!w_esc.view.plain_text().is_empty());
    }

    #[test]
    fn atomic_swap_composer_exposes_and_toggles_taker_raw_asset() {
        let obs = sample_seat_observation();
        let vp = ViewportSize::new(120, 40);
        let mut st = SeatUiState::default();

        // Tab 2 -> advance twice (`]`, `]`) to `Atomic Swaps` section.
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
        )
        .state;
        for _ in 0..2 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(
            crate::composer::bundle_field_count(crate::BundleSection::AtomicSwaps),
            8
        );

        // Move down 5 times to field index 5 (`Taker Raw?: false`) and toggle with `Right`.
        for _ in 0..5 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let toggled = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Right, SeatKeyModifiers::NONE),
        );
        assert!(toggled.state.bundle_fields.swap_taker_raw);
        let rendered = toggled.view.plain_text();
        assert!(rendered.contains("Taker Raw?: true"), "view:\n{rendered}");

        // Move to `Taker Amount` (index 7) and adjust, verifying all 8 fields align.
        let mut st2 = toggled.state;
        for _ in 0..2 {
            st2 = handle_seat_key(
                &obs,
                st2,
                PassKind::SubPassB,
                None,
                vp,
                key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            )
            .state;
        }
        st2 = handle_seat_key(
            &obs,
            st2,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Right, SeatKeyModifiers::NONE),
        )
        .state;
        assert_eq!(st2.bundle_fields.swap_taker_amount, 1_250);

        let staged = handle_seat_key(
            &obs,
            st2,
            PassKind::SubPassB,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        let Some(intent) = staged.intent else {
            panic!("expected UpdateBundle intent");
        };
        assert_eq!(intent.kind, SeatIntentKind::UpdateBundle);
        let Some(BundleDraftAction::StageAtomicSwap(prop)) = intent.bundle_action else {
            panic!("expected StageAtomicSwap");
        };
        assert_eq!(prop.taker_asset, AssetId::Raw(1));
        assert_eq!(prop.taker_amount, 1_250);
    }

    #[test]
    fn center_tabs_with_resume_digest_open_offset_scroll_and_keep_bottom_rows_reachable() {
        use league_seat_types::{ReceivedWhisperView, WhisperInboxSnapshot};

        let mut obs = sample_seat_observation();
        for t in 1..=2u8 {
            obs.public_receipts.push(PublicSweepReceipt {
                turn: t,
                non_reveal_seats: Vec::new(),
                regent_acted_seats: Vec::new(),
                converted_to_ai: Vec::new(),
                escrows_finished: Vec::new(),
                escrows_cancelled_or_forfeited: Vec::new(),
                atomic_swaps_settled: 0,
                converter_batches_run: 0,
                converter_orders_clamped: 0,
                checks_cashed: Vec::new(),
                checks_bounced: Vec::new(),
                cartel_evictions: Vec::new(),
                projects_completed: 0,
                project_orders_clamped: 0,
                total_upkeep_shortfall_debt: 0,
                total_spoilage_clawed_back: 0,
                broken_promises: Vec::new(),
                elected_officers: None,
                charters_awarded: Vec::new(),
                public_forecasts: Vec::new(),
                newly_activated_shocks: Vec::new(),
                cred_debt_repaid: 0,
                charter_cred_burned: 0,
                town_import_cred_spent: 0,
                works_stipend_cred_minted: 0,
                batch_trades_cleared: 0,
                fills: Vec::new(),
                wash_freeze_settlements: Vec::new(),
                season_closed: false,
                pbrs_deltas: vec![0; 4],
            });
        }

        let compact_vp = ViewportSize::new(80, 24);
        let mut st = SeatUiState::default();
        st.set_whisper_inbox(WhisperInboxSnapshot {
            current_sub_round: 1,
            pending_in_window: 0,
            messages: vec![ReceivedWhisperView {
                turn: 2,
                sub_round: 1,
                sender_seat: 1,
                sender_guild_escaped: "Boreal".to_owned(),
                seq: 1,
                header_kind: "SpotOffer".to_owned(),
                header_summary_escaped: "Buy 1 @ 1000".to_owned(),
                body_escaped: "bottom whisper msg".to_owned(),
                word_count: 5,
            }],
            last_status: None,
        });
        let collapsed_total =
            render::center_tab_active_row_and_total(&obs, &st, None, compact_vp).1;
        st.set_resume_digest_open(true);
        let prefix = render::center_tab_prefix_len(&obs, &st, None, compact_vp);
        assert!(prefix > 5);
        assert_eq!(
            render::center_tab_active_row_and_total(&obs, &st, None, compact_vp).1,
            collapsed_total + prefix
        );

        let center_offset = |view: &league_seat_types::SeatScreenView| -> (usize, usize) {
            let panel = view
                .zones
                .iter()
                .find(|z| z.zone == ViewZoneId::CenterTabs)
                .map(|z| &z.panel);
            match panel.and_then(|p| p.scroll) {
                Some(s) => (s.offset, s.total),
                None => panic!("expected CenterTabs scroll"),
            }
        };

        // Drive each of Tabs 1..=4 down to the very bottom at 80x24 and verify bottom rows stay reachable.
        for tab_key in ['1', '2', '3', '4'] {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                compact_vp,
                key(SeatKeyCode::Char(tab_key), SeatKeyModifiers::NONE),
            )
            .state;
            let expected_total =
                render::center_tab_active_row_and_total(&obs, &st, None, compact_vp).1;
            let mut last_off = 0usize;
            for _ in 0..expected_total + 5 {
                let step = handle_seat_key(
                    &obs,
                    st,
                    PassKind::SubPassA,
                    None,
                    compact_vp,
                    key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
                );
                st = step.state;
                let (off, tot) = center_offset(&step.view);
                assert_eq!(tot, expected_total);
                last_off = off;
            }
            assert_eq!(last_off, expected_total.saturating_sub(1));
        }

        // Navigating fields 0 -> 1 on Tab 1 must scroll past `prefix` to keep active field visible!
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Char('1'), SeatKeyModifiers::NONE),
        )
        .state;
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Home, SeatKeyModifiers::NONE),
        )
        .state;
        let step_f1 = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
        );
        let (f1_off, _) = center_offset(&step_f1.view);
        assert!(
            f1_off >= prefix.saturating_sub(2),
            "expected field 1 nav to scroll past resume digest prefix={prefix}, got off={f1_off}"
        );
    }

    #[test]
    fn chronicle_ledger_drawer_and_end_of_season_clamp_scroll_against_rendered_total() {
        use league_seat_types::{
            EndOfSeasonData, FinalScoreboard, ReplayExportState, TranscriptExportState,
        };

        let obs = sample_seat_observation();
        let vp = ViewportSize::new(100, 30);

        // 1. Sweep Chronicle modal clamps PageDown / Down at total - 1 and responds on 1 Up.
        let mut st_chron = handle_seat_key(
            &obs,
            SeatUiState::default(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('r'), SeatKeyModifiers::NONE),
        )
        .state;
        for _ in 0..8 {
            st_chron = handle_seat_key(
                &obs,
                st_chron,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let max_chron = render::chronicle_modal_total_rows(&obs, &st_chron).saturating_sub(1);
        assert_eq!(st_chron.chronicle_scroll, max_chron);
        let chron_up = handle_seat_key(
            &obs,
            st_chron,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(chron_up.state.chronicle_scroll, max_chron.saturating_sub(1));

        // 2. Ledger drawer clamps PageDown / Down at total - 1 and responds on 1 Up.
        let mut st_drawer = handle_seat_key(
            &obs,
            SeatUiState::default(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('v'), SeatKeyModifiers::NONE),
        )
        .state;
        for _ in 0..8 {
            st_drawer = handle_seat_key(
                &obs,
                st_drawer,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        let max_drawer = render::ledger_drawer_total_rows(&st_drawer).saturating_sub(1);
        assert!(max_drawer > 0);
        assert_eq!(st_drawer.ledger_drawer_scroll, max_drawer);
        let drawer_up = handle_seat_key(
            &obs,
            st_drawer,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(drawer_up.state.ledger_drawer_scroll, max_drawer - 1);

        // 3. End-of-Season Tab 4 clamps PageDown / Down and responds immediately on 1 Up.
        let eos_data = EndOfSeasonData {
            table_id: TableId(55),
            closed_turn: Turn(25),
            scoreboard: FinalScoreboard {
                table_id: TableId(55),
                closed_turn: 25,
                standings: Vec::new(),
            },
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let mut eos_ui = handle_end_of_season_key(
            &eos_data,
            EndOfSeasonUiState::new(),
            None,
            vp,
            key(SeatKeyCode::Char('4'), SeatKeyModifiers::NONE),
        )
        .state;
        let max_eos = render::end_of_season_total_rows(&eos_data, &eos_ui).saturating_sub(1);
        assert!(max_eos > 0);
        for _ in 0..6 {
            eos_ui = handle_end_of_season_key(
                &eos_data,
                eos_ui,
                None,
                vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(eos_ui.scroll(), max_eos);
        let eos_up = handle_end_of_season_key(
            &eos_data,
            eos_ui,
            None,
            vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(eos_up.state.scroll(), max_eos - 1);
    }

    #[test]
    fn screen_reader_scroll_clamps_pagedown_and_drives_open_modals() {
        let mut obs = sample_seat_observation();
        for t in 1..=2u8 {
            obs.public_receipts.push(PublicSweepReceipt {
                turn: t,
                non_reveal_seats: Vec::new(),
                regent_acted_seats: Vec::new(),
                converted_to_ai: Vec::new(),
                escrows_finished: Vec::new(),
                escrows_cancelled_or_forfeited: Vec::new(),
                atomic_swaps_settled: 0,
                converter_batches_run: 0,
                converter_orders_clamped: 0,
                checks_cashed: Vec::new(),
                checks_bounced: Vec::new(),
                cartel_evictions: Vec::new(),
                projects_completed: 0,
                project_orders_clamped: 0,
                total_upkeep_shortfall_debt: 0,
                total_spoilage_clawed_back: 0,
                broken_promises: Vec::new(),
                elected_officers: None,
                charters_awarded: Vec::new(),
                public_forecasts: Vec::new(),
                newly_activated_shocks: Vec::new(),
                cred_debt_repaid: 0,
                charter_cred_burned: 0,
                town_import_cred_spent: 0,
                works_stipend_cred_minted: 0,
                batch_trades_cleared: 0,
                fills: Vec::new(),
                wash_freeze_settlements: Vec::new(),
                season_closed: false,
                pbrs_deltas: vec![0; 4],
            });
        }
        let compact_vp = ViewportSize::new(80, 24);
        let mut st = SeatUiState::default();
        st.set_screen_reader(true);

        // 1. PageDown clamps to total_rows - 1 cleanly (zero invisible overshoot).
        let sr_total = render::screen_reader_target_and_total(&obs, &st).1;
        for _ in 0..20 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                compact_vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(st.screen_reader_scroll(), sr_total.saturating_sub(1));
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        )
        .state;
        assert_eq!(st.screen_reader_scroll(), sr_total.saturating_sub(2));

        // 2. Opening Chronicle (`r`) resets `screen_reader_scroll` to 0 and scrolls/clamps within modal.
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Char('r'), SeatKeyModifiers::NONE),
        )
        .state;
        assert!(st.chronicle_open());
        assert_eq!(st.screen_reader_scroll(), 0);

        let chron_max = render::chronicle_modal_total_rows(&obs, &st);
        assert!(chron_max > 25);
        for _ in 0..8 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                compact_vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(st.screen_reader_scroll(), chron_max);
        let chron_up = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(chron_up.state.screen_reader_scroll(), chron_max - 1);
        assert_eq!(
            chron_up.view.zones[0].panel.scroll.map(|s| s.offset),
            Some(chron_max - 1)
        );
        let chron_switch = handle_seat_key(
            &obs,
            chron_up.state,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
        );
        assert_eq!(chron_switch.state.screen_reader_scroll(), 0);
        st = handle_seat_key(
            &obs,
            chron_switch.state,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Esc, SeatKeyModifiers::NONE),
        )
        .state;
        assert!(!st.chronicle_open());

        // 3. Ledger drawer (`v`) also scrolls `screen_reader_scroll` cleanly and clamps without overshoot.
        st = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Char('v'), SeatKeyModifiers::NONE),
        )
        .state;
        assert!(st.ledger_drawer_open());
        assert_eq!(st.screen_reader_scroll(), 0);
        let drawer_max = render::ledger_drawer_total_rows(&st);
        for _ in 0..4 {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                compact_vp,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(st.screen_reader_scroll(), drawer_max);
        let drawer_up = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassA,
            None,
            compact_vp,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(drawer_up.state.screen_reader_scroll(), drawer_max - 1);
    }

    #[test]
    fn dark_contrast_center_field_hierarchy_and_responsive_status_hints() {
        use league_seat_types::{
            CreditTier, EndOfSeasonData, FinalScoreboard, LedgerProofView, MandateKind,
            PrivateMandate, ReplayExportState, TranscriptExportState, Turn, ViewColor,
        };

        let obs = sample_seat_observation();
        let vp_compact = ViewportSize::new(80, 24);
        let vp_wide = ViewportSize::new(100, 30);

        // 1. All 4 CenterTabs highlight their active `> ...` field row with Cyan+Bold (and Bold in --no-color)
        //    and emit zero ViewColor::DarkGray anywhere.
        for tab_char in ['1', '2', '3', '4'] {
            let mut st = SeatUiState::default();
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp_wide,
                key(SeatKeyCode::Char(tab_char), SeatKeyModifiers::NONE),
            )
            .state;
            let color_view = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp_wide);
            let Some(center) = color_view.zone(ViewZoneId::CenterTabs) else {
                panic!("missing CenterTabs");
            };
            if let Some(tabs) = &center.tabs {
                for item in &tabs.tabs {
                    assert_ne!(item.label.style.fg, ViewColor::DarkGray);
                }
            }
            let active_rows: Vec<_> = center
                .rows
                .iter()
                .filter(|r| r.plain_text().starts_with("> "))
                .collect();
            assert_eq!(active_rows.len(), 1, "tab {tab_char} active row");
            assert!(
                active_rows[0]
                    .spans
                    .iter()
                    .any(|sp| { sp.style.fg == ViewColor::Cyan && sp.style.bold })
            );
            for row in &center.rows {
                for sp in &row.spans {
                    assert_ne!(sp.style.fg, ViewColor::DarkGray);
                }
            }

            st.set_no_color(true);
            let mono_view = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp_wide);
            let Some(mono_center) = mono_view.zone(ViewZoneId::CenterTabs) else {
                panic!("missing mono CenterTabs");
            };
            let mono_active: Vec<_> = mono_center
                .rows
                .iter()
                .filter(|r| r.plain_text().starts_with("> "))
                .collect();
            assert_eq!(mono_active.len(), 1);
            assert!(
                mono_active[0]
                    .spans
                    .iter()
                    .any(|sp| { sp.style.fg == ViewColor::Reset && sp.style.bold })
            );
        }

        // 2. EndOfSeason Tab 2 '▼ Unmet (+0)' uses non-DarkGray contrast (Yellow) and fits status bars at 80 & 100.
        let eos_data = EndOfSeasonData {
            table_id: TableId(5),
            closed_turn: Turn(12),
            scoreboard: FinalScoreboard {
                table_id: TableId(5),
                closed_turn: 12,
                standings: Vec::new(),
            },
            revealed_mandates: vec![PrivateMandate {
                kind: MandateKind::MaintainCleanCredit {
                    min_tier: CreditTier::Aaa,
                },
                bonus_equity: 2_500,
            }],
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let mut eos_ui = EndOfSeasonUiState::new();
        eos_ui = handle_end_of_season_key(
            &eos_data,
            eos_ui,
            None,
            vp_compact,
            key(SeatKeyCode::Char('2'), SeatKeyModifiers::NONE),
        )
        .state;
        let eos_80 = render_end_of_season_screen(&eos_data, &eos_ui, None, vp_compact);
        let Some(eos_panel) = eos_80.zone(ViewZoneId::SingleFull) else {
            panic!("missing EOS panel");
        };
        let unmet_spans: Vec<_> = eos_panel
            .rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .filter(|sp| sp.text.contains("▼ Unmet (+0)"))
            .collect();
        assert_eq!(unmet_spans.len(), 1);
        assert_eq!(unmet_spans[0].style.fg, ViewColor::Yellow);

        for vp in [vp_compact, vp_wide] {
            let eos_view = render_end_of_season_screen(&eos_data, &eos_ui, None, vp);
            let Some(st_line) = &eos_view.status_line else {
                panic!("missing EOS status line");
            };
            let left_s: String = st_line.left.iter().map(|s| s.text.as_str()).collect();
            let right_s: String = st_line.right.iter().map(|s| s.text.as_str()).collect();
            assert!(
                left_s.chars().count() <= usize::from(vp.width),
                "EOS left too wide at {}: {left_s}",
                vp.width
            );
            assert!(
                right_s.chars().count() <= usize::from(vp.width),
                "EOS right too wide at {}: {right_s}",
                vp.width
            );
            assert!(left_s.contains("q/Esc:Quit") || right_s.contains("q/Esc:Quit"));
            assert!(right_s.contains("t(Tab4):Tx") || left_s.contains("t(Tab4):Tx"));
        }

        // 3. Turn & ScreenReader status bars keep Ctrl+L:Lock q:Quit within 80 and 100 cols even in edit + proof modes.
        for vp in [vp_compact, vp_wide] {
            for sr in [false, true] {
                for edit_key in [None, Some('e'), Some('n')] {
                    let mut st = SeatUiState::default();
                    st.set_screen_reader(sr);
                    st.set_resume_digest_open(true);
                    st.set_ledger_proof(Some(LedgerProofView {
                        validated_ledger_index: 294,
                        network_id: 21337,
                        authority_address: "rAuth".to_owned(),
                        table_domain_id: "aa".repeat(32),
                        verified_batches: 1,
                        verified_inner_legs: 2,
                        last_settled_turn: 3,
                    }));
                    if let Some(ch) = edit_key {
                        st = handle_seat_key(
                            &obs,
                            st,
                            PassKind::SubPassA,
                            None,
                            vp,
                            key(SeatKeyCode::Char(ch), SeatKeyModifiers::NONE),
                        )
                        .state;
                    }
                    let view = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp);
                    let Some(st_line) = &view.status_line else {
                        panic!("missing turn status_line");
                    };
                    let left_s: String = st_line.left.iter().map(|s| s.text.as_str()).collect();
                    let right_s: String = st_line.right.iter().map(|s| s.text.as_str()).collect();
                    assert!(
                        left_s.chars().count() <= usize::from(vp.width),
                        "turn left overflow w={} sr={sr}: {left_s}",
                        vp.width
                    );
                    assert!(
                        right_s.chars().count() <= usize::from(vp.width),
                        "turn right overflow w={} sr={sr}: {right_s}",
                        vp.width
                    );
                    assert!(
                        right_s.ends_with("Ctrl+L:Lock q:Quit"),
                        "missing Lock/Quit at w={} sr={sr}: {right_s}",
                        vp.width
                    );
                }
            }
        }
    }

    #[test]
    fn lobby_80x24_status_fits_and_eos_scoreboard_max_scroll_renders_final_row() {
        use league_seat_types::{
            CreditTier, EndOfSeasonData, FinalScoreboard, LobbyCliOverrides, ReplayExportState,
            SeatScoreEntry, TranscriptExportState, Turn, ViewScroll,
        };

        let vp_80 = ViewportSize::new(80, 24);
        let vp_100 = ViewportSize::new(100, 30);

        let lobby_80 = render_lobby_screen(&LobbyState::new(), LobbyCliOverrides::default(), vp_80);
        let Some(lobby_st_80) = &lobby_80.status_line else {
            panic!("missing 80x24 lobby status_line");
        };
        let left_80: String = lobby_st_80.left.iter().map(|s| s.text.as_str()).collect();
        assert!(
            left_80.chars().count() <= 80,
            "80x24 lobby status too wide ({}): {left_80}",
            left_80.chars().count()
        );
        assert!(left_80.contains("Enter:Start"));
        assert!(left_80.contains("q/Esc:Quit"));

        let lobby_100 =
            render_lobby_screen(&LobbyState::new(), LobbyCliOverrides::default(), vp_100);
        let Some(lobby_st_100) = &lobby_100.status_line else {
            panic!("missing 100x30 lobby status_line");
        };
        let left_100: String = lobby_st_100.left.iter().map(|s| s.text.as_str()).collect();
        assert!(left_100.contains("Enter: Start"));
        assert!(left_100.contains("q/Esc: Quit"));

        let standings: Vec<SeatScoreEntry> = (0..6u8)
            .map(|seat| SeatScoreEntry {
                seat,
                project_equity: 5_000,
                net_asset_equity: 8_000,
                mandate_bonus: 0,
                total_equity: 13_000 - i64::from(seat) * 500,
                credit_tier: CreditTier::Aaa,
                hard_credit_defaults: 0,
                bond_breaches: 0,
                broken_promises: 0,
                honor_penalties: 0,
            })
            .collect();
        let eos_data = EndOfSeasonData {
            table_id: TableId(66),
            closed_turn: Turn(24),
            scoreboard: FinalScoreboard {
                table_id: TableId(66),
                closed_turn: 24,
                standings,
            },
            revealed_mandates: Vec::new(),
            close_predicates: Vec::new(),
            season_metrics: Vec::new(),
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        let mut eos_ui = EndOfSeasonUiState::new();
        assert_eq!(render::end_of_season_total_rows(&eos_data, &eos_ui), 14);
        for _ in 0..10 {
            eos_ui = handle_end_of_season_key(
                &eos_data,
                eos_ui,
                None,
                vp_80,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(eos_ui.scroll(), 13);
        let scrolled_view = render_end_of_season_screen(&eos_data, &eos_ui, None, vp_80);
        let Some(panel) = scrolled_view.zone(ViewZoneId::SingleFull) else {
            panic!("missing Scoreboard panel");
        };
        let table_len = panel.table.as_ref().map_or(0, |t| t.rows.len());
        assert_eq!(table_len, 6);
        assert_eq!(panel.rows.len(), 8);
        assert_eq!(
            panel.scroll,
            Some(ViewScroll {
                offset: 13,
                total: 14,
            })
        );
        assert!(13 - table_len < panel.rows.len());
    }

    #[test]
    fn help_modal_toggles_scrolls_respects_text_edit_and_screen_reader() {
        let obs = sample_seat_observation();
        let vp_80 = ViewportSize::new(80, 24);
        let vp_100 = ViewportSize::new(100, 30);

        // 1. Wide and compact turn status bars include ?:Help cleanly without overflow.
        for vp in [vp_80, vp_100] {
            let view = render_turn_screen(&obs, &SeatUiState::new(), PassKind::SubPassA, None, vp);
            let Some(st_line) = &view.status_line else {
                panic!("missing status_line at {:?}", vp);
            };
            let right_s: String = st_line.right.iter().map(|s| s.text.as_str()).collect();
            assert!(
                right_s.chars().count() <= usize::from(vp.width),
                "overflow at {:?}: {right_s}",
                vp
            );
            assert!(right_s.contains("?:Help"), "missing ?:Help in {right_s}");
            assert!(right_s.ends_with("Ctrl+L:Lock q:Quit"));
        }

        // 2. `?` opens ViewModal, repeat `?` does not bounce-close, scrolling works & clamps, `Esc`/`q`/`?`/`F1` closes.
        let opened = handle_seat_key(
            &obs,
            SeatUiState::new(),
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
        );
        assert!(opened.state.help_open());
        assert_eq!(
            opened.intent.as_ref().map(|i| i.kind),
            Some(SeatIntentKind::OpenHelpModal)
        );
        assert!(opened.view.modal.is_some());
        let opened_txt = opened.view.plain_text();
        assert!(opened_txt.contains("Keybindings & Phase Quick Reference"));
        assert!(opened_txt.contains("TalkAndMarket"));
        assert!(opened_txt.contains("AwaitingMandateReveal"));

        let mut rep_st = handle_seat_key(
            &obs,
            opened.state,
            PassKind::SubPassA,
            None,
            vp_100,
            SeatKeyEvent::repeated(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
        )
        .state;
        assert!(rep_st.help_open());

        let max_scroll = render::help_modal_total_rows().saturating_sub(1);
        for _ in 0..8 {
            rep_st = handle_seat_key(
                &obs,
                rep_st,
                PassKind::SubPassA,
                None,
                vp_100,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            )
            .state;
        }
        assert_eq!(rep_st.help_scroll, max_scroll);
        let step_up = handle_seat_key(
            &obs,
            rep_st,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Up, SeatKeyModifiers::NONE),
        );
        assert_eq!(step_up.state.help_scroll, max_scroll - 1);
        let step_home = handle_seat_key(
            &obs,
            step_up.state,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Home, SeatKeyModifiers::NONE),
        );
        assert_eq!(step_home.state.help_scroll, 0);

        let closed_q = handle_seat_key(
            &obs,
            step_home.state,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Char('q'), SeatKeyModifiers::NONE),
        );
        assert!(!closed_q.state.help_open());
        assert_eq!(
            closed_q.intent.as_ref().map(|i| i.kind),
            Some(SeatIntentKind::CloseHelpModal)
        );

        // 3. `F1` opens Help, `--no-color` strips modal palette styling, and `Ctrl+L` closes & locks.
        let mut nc_state = SeatUiState::new();
        nc_state.set_no_color(true);
        let f1_open = handle_seat_key(
            &obs,
            nc_state,
            PassKind::SubPassA,
            None,
            vp_80,
            key(SeatKeyCode::F(1), SeatKeyModifiers::NONE),
        );
        assert!(f1_open.state.help_open());
        let Some(modal) = &f1_open.view.modal else {
            panic!("expected help ViewModal");
        };
        if let Some(title) = &modal.panel.title {
            assert_eq!(title.style.fg, ViewColor::Reset);
            assert_eq!(title.style.bg, ViewColor::Reset);
        }
        let handoff = handle_seat_key(
            &obs,
            f1_open.state,
            PassKind::SubPassA,
            None,
            vp_80,
            key(SeatKeyCode::Char('l'), SeatKeyModifiers::CTRL),
        );
        assert!(!handoff.state.help_open());
        assert_eq!(
            handoff.intent.as_ref().map(|i| i.kind),
            Some(SeatIntentKind::LockAndHandOff)
        );

        // 4. Typing `?` during whisper/composer/notes editing inserts `?` instead of opening Help.
        for edit_key in ['e', 'n'] {
            let mut st = SeatUiState::new();
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp_100,
                key(SeatKeyCode::Char(edit_key), SeatKeyModifiers::NONE),
            )
            .state;
            let typed = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp_100,
                key(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
            );
            assert!(!typed.state.help_open());
            assert!(typed.intent.is_none());
            if edit_key == 'e' {
                assert!(typed.state.composer_draft().contains('?'));
            } else {
                assert!(typed.state.notes_draft().contains('?'));
            }
        }
        let mut w_st = SeatUiState::new();
        w_st = handle_seat_key(
            &obs,
            w_st,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Char('4'), SeatKeyModifiers::NONE),
        )
        .state;
        w_st = handle_seat_key(
            &obs,
            w_st,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Char('e'), SeatKeyModifiers::NONE),
        )
        .state;
        let w_typed = handle_seat_key(
            &obs,
            w_st,
            PassKind::SubPassA,
            None,
            vp_100,
            key(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
        );
        assert!(!w_typed.state.help_open());
        assert_eq!(w_typed.state.whisper_draft(), "?");

        // 5. `--screen-reader` mode renders linear header & scrolls cleanly without overshoot.
        let mut sr_st = SeatUiState::new();
        sr_st.set_screen_reader(true);
        sr_st.screen_reader_scroll = 9;
        let mut sr_open = handle_seat_key(
            &obs,
            sr_st,
            PassKind::SubPassA,
            None,
            vp_80,
            key(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
        );
        assert!(sr_open.state.help_open());
        assert_eq!(sr_open.state.screen_reader_scroll(), 0);
        assert!(
            sr_open
                .view
                .plain_text()
                .contains("=== ACTIVE MODAL: KEYBINDINGS & HELP ===")
        );
        let help_sr_max = render::help_modal_total_rows();
        for _ in 0..8 {
            sr_open = handle_seat_key(
                &obs,
                sr_open.state,
                PassKind::SubPassA,
                None,
                vp_80,
                key(SeatKeyCode::PageDown, SeatKeyModifiers::NONE),
            );
        }
        assert_eq!(sr_open.state.screen_reader_scroll(), help_sr_max);
        let sr_close = handle_seat_key(
            &obs,
            sr_open.state,
            PassKind::SubPassA,
            None,
            vp_80,
            key(SeatKeyCode::Esc, SeatKeyModifiers::NONE),
        );
        assert!(!sr_close.state.help_open());
        assert_eq!(
            sr_close.intent.as_ref().map(|i| i.kind),
            Some(SeatIntentKind::CloseHelpModal)
        );
    }

    #[test]
    fn screen_reader_accessibility_flattens_table_headers_order_and_modal_table() {
        use league_seat_types::{
            ScreenLayout, SeatScreenView, ViewLabel, ViewModal, ViewPanel, ViewRow, ViewTable,
            ViewTableCell, ViewTableColumn, ViewTableRow, ViewZoneId, ViewZonePanel,
        };

        let zone_table = ViewTable {
            columns: vec![
                ViewTableColumn {
                    header: ViewLabel::plain("Seat".to_owned()),
                    width: league_seat_types::ViewSizeHint::Fixed(4),
                    alignment: ViewAlign::Left,
                },
                ViewTableColumn {
                    header: ViewLabel::plain("CRED".to_owned()),
                    width: league_seat_types::ViewSizeHint::Fixed(6),
                    alignment: ViewAlign::Right,
                },
            ],
            rows: vec![ViewTableRow {
                cells: vec![
                    ViewTableCell::plain("S0".to_owned()),
                    ViewTableCell::plain("15000".to_owned()),
                ],
                style: league_seat_types::ViewStyle::plain(),
            }],
            selected_row: None,
        };
        let modal_table = ViewTable {
            columns: vec![ViewTableColumn {
                header: ViewLabel::plain("Key".to_owned()),
                width: league_seat_types::ViewSizeHint::Fixed(5),
                alignment: ViewAlign::Left,
            }],
            rows: vec![ViewTableRow {
                cells: vec![ViewTableCell::plain("Enter".to_owned())],
                style: league_seat_types::ViewStyle::plain(),
            }],
            selected_row: None,
        };
        let view = SeatScreenView {
            layout: ScreenLayout::single_panel(ViewportSize::new(80, 24)),
            zones: vec![ViewZonePanel {
                zone: ViewZoneId::SingleFull,
                panel: ViewPanel {
                    title: Some(ViewLabel::plain("Ledger".to_owned())),
                    alignment: ViewAlign::Left,
                    bordered: true,
                    tabs: None,
                    table: Some(zone_table),
                    rows: vec![ViewRow::from_plain("Trailing footer hint".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
            }],
            status_line: None,
            modal: Some(ViewModal {
                panel: ViewPanel {
                    title: Some(ViewLabel::plain("Details".to_owned())),
                    alignment: ViewAlign::Left,
                    bordered: true,
                    tabs: None,
                    table: Some(modal_table),
                    rows: vec![ViewRow::from_plain("Modal prose".to_owned())],
                    selected_row: None,
                    scroll: None,
                },
                width_pct: 60,
                height_pct: 60,
            }),
        };

        let flattened = crate::apply_accessibility(view, true, true);
        assert!(flattened.modal.is_none());
        let lines: Vec<String> = flattened.zones[0]
            .panel
            .rows
            .iter()
            .map(ViewRow::plain_text)
            .collect();
        assert_eq!(
            lines,
            vec![
                "=== ACTIVE MODAL: Details ===".to_owned(),
                "Key".to_owned(),
                "Enter".to_owned(),
                "Modal prose".to_owned(),
                String::new(),
                "=== LEDGER ===".to_owned(),
                "Seat | CRED".to_owned(),
                "S0 | 15000".to_owned(),
                "Trailing footer hint".to_owned(),
            ]
        );
    }

    #[test]
    fn terminal_turn_32_auto_deadlines_and_increment_from_auto_sentinel() {
        let vp = ViewportSize::new(100, 30);
        let mut obs_t32 = sample_seat_observation();
        obs_t32.turn = league_seat_types::HARD_TURN_CAP;

        let mut st_t32 = SeatUiState::new();
        // Advance to CreateCheck (index 2) and press Enter.
        for _ in 0..2 {
            st_t32 = handle_seat_key(
                &obs_t32,
                st_t32,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        let check_view = render_turn_screen(&obs_t32, &st_t32, PassKind::SubPassA, None, vp);
        assert!(
            check_view
                .plain_text()
                .contains("cannot extend beyond Turn 32")
        );
        let check_step = handle_seat_key(
            &obs_t32,
            st_t32.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        match check_step.intent.and_then(|i| i.market_action) {
            Some(MarketAction::CreateCheck { check, .. }) => {
                assert_eq!(check.due_turn, 32);
                assert!(check.expiration_turn <= league_seat_types::HARD_TURN_CAP);
                assert_eq!(check.expiration_turn, 32);
            }
            other => panic!("expected CreateCheck, got {other:?}"),
        }

        // Advance to CreateEscrow (index 4) and press Enter.
        let mut st_esc = st_t32;
        for _ in 0..2 {
            st_esc = handle_seat_key(
                &obs_t32,
                st_esc,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        let esc_step = handle_seat_key(
            &obs_t32,
            st_esc,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        match esc_step.intent.and_then(|i| i.market_action) {
            Some(MarketAction::CreateEscrow { escrow, .. }) => {
                assert!(escrow.cancel_after_turn <= league_seat_types::HARD_TURN_CAP);
                assert_eq!(escrow.cancel_after_turn, 32);
            }
            other => panic!("expected CreateEscrow, got {other:?}"),
        }

        // On Turn 10, `+` from sentinel 0 advances CreateCheck.expiration_turn and CreateEscrow.cancel_after_turn to 11.
        let mut obs_t10 = sample_seat_observation();
        obs_t10.turn = 10;
        let mut st_inc = SeatUiState::new();
        for _ in 0..2 {
            st_inc = handle_seat_key(
                &obs_t10,
                st_inc,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        for _ in 0..5 {
            st_inc = handle_seat_key(
                &obs_t10,
                st_inc,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            )
            .state;
        }
        st_inc = handle_seat_key(
            &obs_t10,
            st_inc,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('+'), SeatKeyModifiers::NONE),
        )
        .state;
        let check_inc_step = handle_seat_key(
            &obs_t10,
            st_inc.clone(),
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        match check_inc_step.intent.and_then(|i| i.market_action) {
            Some(MarketAction::CreateCheck { check, .. }) => {
                assert_eq!(check.expiration_turn, 11);
            }
            other => panic!("expected CreateCheck, got {other:?}"),
        }

        for _ in 0..2 {
            st_inc = handle_seat_key(
                &obs_t10,
                st_inc,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
            )
            .state;
        }
        for _ in 0..6 {
            st_inc = handle_seat_key(
                &obs_t10,
                st_inc,
                PassKind::SubPassA,
                None,
                vp,
                key(SeatKeyCode::Down, SeatKeyModifiers::NONE),
            )
            .state;
        }
        st_inc = handle_seat_key(
            &obs_t10,
            st_inc,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Char('+'), SeatKeyModifiers::NONE),
        )
        .state;
        let esc_inc_step = handle_seat_key(
            &obs_t10,
            st_inc,
            PassKind::SubPassA,
            None,
            vp,
            key(SeatKeyCode::Enter, SeatKeyModifiers::NONE),
        );
        match esc_inc_step.intent.and_then(|i| i.market_action) {
            Some(MarketAction::CreateEscrow { escrow, .. }) => {
                assert_eq!(escrow.cancel_after_turn, 11);
            }
            other => panic!("expected CreateEscrow, got {other:?}"),
        }
    }

    #[test]
    fn stage_c_remote_tab4_hints_status_w_clarification_and_too_small_copy() {
        let obs = sample_seat_observation();

        // 1. Too-small view avoids duplicate title clutter and keeps short, clear lines.
        let small = render_turn_screen(
            &obs,
            &SeatUiState::new(),
            PassKind::SubPassA,
            None,
            ViewportSize::new(34, 12),
        );
        assert_eq!(small.layout.mode, ViewLayoutMode::TooSmall);
        let small_panel = &small.zones[0].panel;
        assert_eq!(
            small_panel.title.as_ref().map(|t| t.text.as_str()),
            Some("Merchant League")
        );
        let small_txt = small.plain_text();
        assert!(small_txt.contains("▼ Terminal too small"));
        assert!(small_txt.contains("Minimum: 80x24 (100x30 wide)"));
        assert!(small_txt.contains("Current: 34x12"));
        assert!(small_txt.contains("q / Esc / Ctrl+C: Quit"));

        // 2. Global status left clarifies `w` as Tab 4 whisper-only without exceeding 80/100 cols.
        for vp in [ViewportSize::new(80, 24), ViewportSize::new(100, 30)] {
            let view = render_turn_screen(&obs, &SeatUiState::new(), PassKind::SubPassA, None, vp);
            let Some(st_line) = &view.status_line else {
                panic!("missing status_line at {:?}", vp);
            };
            let left_s: String = st_line.left.iter().map(|s| s.text.as_str()).collect();
            assert!(left_s.chars().count() <= usize::from(vp.width));
            assert!(!left_s.contains("e/w:Draft"), "ambiguous e/w in {left_s}");
            assert!(
                left_s.contains("w(Tab4):Whisper") || left_s.contains("w(T4):Whisp"),
                "missing Tab 4 w hint in {left_s}"
            );
        }

        // 3. Remote Mode (`set_remote_mode(true)`) shows t:RefreshInbox on Tab 4 and Steward ticks in Help.
        let mut st = SeatUiState::new();
        st.active_tab = CenterTab::DiplomaticDesk;
        let local_t4 = render_turn_screen(
            &obs,
            &st,
            PassKind::SubPassA,
            None,
            ViewportSize::new(100, 30),
        )
        .plain_text();
        assert!(local_t4.contains("t:SubRoundTick"));

        st.set_remote_mode(true);
        assert!(st.remote_mode());
        let remote_t4 = render_turn_screen(
            &obs,
            &st,
            PassKind::SubPassB,
            None,
            ViewportSize::new(100, 30),
        )
        .plain_text();
        assert!(remote_t4.contains("t:RefreshInbox"));
        assert!(remote_t4.contains("Steward advances ticks"));
        assert!(!remote_t4.contains("t:SubRoundTick"));

        let remote_help = handle_seat_key(
            &obs,
            st,
            PassKind::SubPassB,
            None,
            ViewportSize::new(100, 30),
            key(SeatKeyCode::Char('?'), SeatKeyModifiers::NONE),
        );
        let help_txt = remote_help.view.plain_text();
        assert!(help_txt.contains("Tab 4 whisper"));
        assert!(help_txt.contains("Refresh whisper inbox"));
    }

    #[test]
    fn narrow_viewport_layouts_wrap_cleanly_within_zone_widths() {
        use league_seat_types::{
            EndOfSeasonData, FinalScoreboard, LedgerProofView, LobbyCliOverrides,
            ReceivedWhisperView, ReplayExportState, SeatScoreEntry, SeatSeasonMetrics,
            TranscriptExportState, TurnClockDisplay, WhisperDeskStatus, WhisperInboxSnapshot,
        };

        let vp_80 = ViewportSize::new(80, 24);
        let vp_100 = ViewportSize::new(100, 30);

        // 1. HeaderBar fits 80x24 (78 inner) & 100x30 (98 inner) even for ClubBot + Closing Window.
        let mut obs_bot = sample_seat_observation();
        obs_bot.turn = 25;
        obs_bot.cancel_locked = true;
        obs_bot.seats[0].identity = SeatIdentity::AiSyndicate;
        obs_bot.active_shocks.push(ActiveShock {
            target_seat: 0,
            kind: ShockKind::DemandSurge,
            magnitude_bps: 1_500,
            expires_after_turn: 27,
        });
        let mut st_hdr = SeatUiState::new();
        st_hdr.set_clock_display(TurnClockDisplay::timed(95, 157));
        for vp in [vp_80, vp_100] {
            let inner_w = usize::from(vp.width).saturating_sub(2);
            let view = render_turn_screen(&obs_bot, &st_hdr, PassKind::SubPassB, None, vp);
            let Some(hdr) = view.zone(ViewZoneId::HeaderBar) else {
                panic!("missing HeaderBar at {vp:?}");
            };
            let title_text = hdr.title.as_ref().map_or("", |t| t.text.as_str());
            assert!(
                title_text.chars().count() <= inner_w,
                "Header title overflow at {vp:?}: {title_text}"
            );
            assert!(
                title_text.contains("ClubBot"),
                "missing role in {title_text}"
            );
            for row in &hdr.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= inner_w,
                    "Header row overflow at {vp:?} ({} > {inner_w}): {txt}",
                    txt.chars().count()
                );
            }
            let hdr_txt = hdr
                .rows
                .iter()
                .map(|r| r.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(hdr_txt.contains("35.00% roll each Sweep"));
            assert!(hdr_txt.contains("(cap T32)"));
            assert!(hdr_txt.contains("TM: S"));
            assert!(hdr_txt.contains("Chair:"));
        }

        // 2. Club Mode Lobby stays <= 74 cols per line at 80x24 and 100x30.
        let lobby_view =
            render_lobby_screen(&LobbyState::new(), LobbyCliOverrides::default(), vp_80);
        let Some(lobby_panel) = lobby_view.zone(ViewZoneId::SingleFull) else {
            panic!("missing Lobby panel");
        };
        for row in &lobby_panel.rows {
            let txt = row.plain_text();
            assert!(
                txt.chars().count() <= 74,
                "Lobby row > 74 cols ({}): {txt}",
                txt.chars().count()
            );
        }
        assert!(
            lobby_view
                .plain_text()
                .contains("Human (Regent fallback: Auto)")
        );

        // 3. Modals pre-wrap cleanly to inner widths at 80x24 (Help <= 66, Drawer <= 58).
        let mut obs = sample_seat_observation();
        obs.seats[0].raw = vec![500, 300, 0, 0];
        obs.offers.insert(
            7,
            CredOffer {
                offer_id: 7,
                maker: 1,
                side: OfferSide::Sell,
                good: AssetId::Raw(0),
                remaining_units: 250,
                price_per_unit_cred: 1_200,
                locked_cred: 0,
                domain_id: None,
                is_hybrid: false,
                created_turn: 1,
            },
        );
        let mut st = SeatUiState::new();
        st.set_ledger_proof(Some(LedgerProofView {
            validated_ledger_index: 294,
            network_id: 21337,
            authority_address: "rAuthorityPublic11111111111111111".to_owned(),
            table_domain_id: "ab".repeat(32),
            verified_batches: 2,
            verified_inner_legs: 8,
            last_settled_turn: 3,
        }));
        for remote in [false, true] {
            let mut st_h = st.clone();
            st_h.set_remote_mode(remote);
            st_h.set_help_open(true);
            let h_view = render_turn_screen(&obs, &st_h, PassKind::SubPassA, None, vp_80);
            let Some(h_modal) = h_view.modal else {
                panic!("missing help modal");
            };
            for row in &h_modal.panel.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= 66,
                    "Help row > 66 cols ({}): {txt}",
                    txt.chars().count()
                );
            }
        }
        let mut st_d = st.clone();
        st_d.set_ledger_drawer_open(true);
        let d_view = render_turn_screen(&obs, &st_d, PassKind::SubPassA, None, vp_80);
        let Some(d_modal) = d_view.modal else {
            panic!("missing ledger drawer modal");
        };
        for row in &d_modal.panel.rows {
            let txt = row.plain_text();
            assert!(
                txt.chars().count() <= 58,
                "LedgerDrawer row > 58 cols ({}): {txt}",
                txt.chars().count()
            );
        }

        // 4. FourZoneWide 100x30 fits PublicLedger <= 28, CenterTabs <= 42, PrivateDrawer <= 24.
        st.whisper_draft =
            "Sending an extended diplomatic whisper proposal across narrow columns.".to_owned();
        st.notes_draft = "class=\"btn-bearer active\" extra note text beyond 24 cols".to_owned();
        st.set_whisper_inbox(WhisperInboxSnapshot {
            current_sub_round: 1,
            pending_in_window: 0,
            messages: vec![ReceivedWhisperView {
                turn: 1,
                sub_round: 1,
                sender_seat: 1,
                sender_guild_escaped: "Boreal Guild".to_owned(),
                seq: 1,
                header_kind: "SpotOffer".to_owned(),
                header_summary_escaped: "Buy 10 Raw0 @ 1200 mCRED".to_owned(),
                body_escaped: "Can trade refined salt after sweep if price holds steady."
                    .to_owned(),
                word_count: 10,
            }],
            last_status: Some(WhisperDeskStatus {
                is_error: true,
                message: "Whisper refused before sending: exceeds 120-word limit".to_owned(),
            }),
        });
        for tab_ch in ['1', '2', '3', '4'] {
            st = handle_seat_key(
                &obs,
                st,
                PassKind::SubPassA,
                None,
                vp_100,
                key(SeatKeyCode::Char(tab_ch), SeatKeyModifiers::NONE),
            )
            .state;
            if tab_ch == '1' || tab_ch == '2' {
                for _ in 0..3 {
                    st = handle_seat_key(
                        &obs,
                        st,
                        PassKind::SubPassA,
                        None,
                        vp_100,
                        key(SeatKeyCode::Char(']'), SeatKeyModifiers::NONE),
                    )
                    .state;
                }
            }
            let view_100 = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp_100);
            let Some(ledger) = view_100.zone(ViewZoneId::PublicLedger) else {
                panic!("missing PublicLedger");
            };
            for row in &ledger.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= 28,
                    "PublicLedger row > 28 cols ({}): {txt}",
                    txt.chars().count()
                );
            }
            let Some(center) = view_100.zone(ViewZoneId::CenterTabs) else {
                panic!("missing CenterTabs");
            };
            let active_count = center
                .rows
                .iter()
                .filter(|r| r.plain_text().starts_with("> "))
                .count();
            assert_eq!(active_count, 1, "tab {tab_ch} active count");
            for row in &center.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= 42,
                    "CenterTabs row > 42 cols on tab {tab_ch} ({}): {txt}",
                    txt.chars().count()
                );
            }
            let Some(drawer) = view_100.zone(ViewZoneId::PrivateDrawer) else {
                panic!("missing PrivateDrawer");
            };
            let drawer_title = drawer.title.as_ref().map_or("", |t| t.text.as_str());
            assert!(
                drawer_title.chars().count() <= 24,
                "PrivateDrawer title > 24 cols: {drawer_title}"
            );
            assert_eq!(
                render::private_drawer_total_rows_for_viewport(&obs, &st, None, vp_100),
                drawer.rows.len()
            );
            for row in &drawer.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= 24,
                    "PrivateDrawer row > 24 cols ({}): {txt}",
                    txt.chars().count()
                );
            }
        }

        // 5. End-of-Season Tabs 1-4 wrap prose & provenance rows at <= 74 cols.
        let mut pred = obs.baseline_predicates.clone();
        pred.season_end.holdings = vec![HoldingMark {
            good: AssetId::Raw(0),
            units: 1_500,
            marked_value: 2_000,
            units_marked_by_bids: 1_000,
            units_at_floor: 500,
            value_at_floor: 500,
        }];
        let eos_data = EndOfSeasonData {
            table_id: TableId(55),
            closed_turn: Turn(25),
            scoreboard: FinalScoreboard {
                table_id: TableId(55),
                closed_turn: 25,
                standings: vec![SeatScoreEntry {
                    seat: 4,
                    project_equity: 8_000,
                    net_asset_equity: 12_000,
                    mandate_bonus: 5_000,
                    total_equity: 25_000,
                    credit_tier: CreditTier::Aaa,
                    hard_credit_defaults: 0,
                    bond_breaches: 0,
                    broken_promises: 0,
                    honor_penalties: 0,
                }],
            },
            revealed_mandates: vec![PrivateMandate {
                kind: MandateKind::MinRefinedVariety {
                    distinct_goods: 2,
                    min_each: 1_500,
                },
                bonus_equity: 5_000,
            }],
            close_predicates: vec![pred],
            season_metrics: vec![SeatSeasonMetrics {
                seat: 4,
                held_enough_but_short_turns: vec![2, 4],
                covered_with_own_offers_but_short_turns: vec![6],
                spoiled_units: 100,
                stranded_units_at_close: 500,
                stranded_value_at_close: 500,
            }],
            export_state: ReplayExportState::Ready,
            transcript_export_state: TranscriptExportState::OffByDefault,
            public_receipts: Vec::new(),
            predicate_turns: Vec::new(),
        };
        for tab_ch in ['1', '2', '3', '4'] {
            let eos_step = handle_end_of_season_key(
                &eos_data,
                EndOfSeasonUiState::new(),
                None,
                vp_80,
                key(SeatKeyCode::Char(tab_ch), SeatKeyModifiers::NONE),
            );
            let Some(eos_panel) = eos_step.view.zone(ViewZoneId::SingleFull) else {
                panic!("missing EOS panel tab {tab_ch}");
            };
            for row in &eos_panel.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= 74,
                    "EOS tab {tab_ch} row > 74 cols ({}): {txt}",
                    txt.chars().count()
                );
            }
        }
    }

    #[test]
    fn resume_digest_curtain_and_neutral_standby_fit_narrow_viewports() {
        let mut obs = sample_seat_observation();
        obs.public_receipts = vec![PublicSweepReceipt {
            turn: 23,
            non_reveal_seats: vec![0],
            regent_acted_seats: vec![0],
            converted_to_ai: Vec::new(),
            escrows_finished: Vec::new(),
            escrows_cancelled_or_forfeited: Vec::new(),
            atomic_swaps_settled: 1,
            converter_batches_run: 2,
            converter_orders_clamped: 0,
            checks_cashed: Vec::new(),
            checks_bounced: Vec::new(),
            cartel_evictions: Vec::new(),
            projects_completed: 1,
            project_orders_clamped: 0,
            total_upkeep_shortfall_debt: 120,
            total_spoilage_clawed_back: 40,
            broken_promises: Vec::new(),
            elected_officers: Some((0, Some(1))),
            charters_awarded: Vec::new(),
            public_forecasts: Vec::new(),
            newly_activated_shocks: vec![ActiveShock {
                target_seat: 0,
                kind: ShockKind::DemandSurge,
                magnitude_bps: 1_500,
                expires_after_turn: 26,
            }],
            cred_debt_repaid: 0,
            charter_cred_burned: 0,
            town_import_cred_spent: 0,
            works_stipend_cred_minted: 0,
            batch_trades_cleared: 3,
            fills: Vec::new(),
            wash_freeze_settlements: Vec::new(),
            season_closed: false,
            pbrs_deltas: vec![200, 0, 0, 0],
        }];

        let mut st = SeatUiState::default();
        st.set_resume_digest_open(true);
        for (vp, max_logical_w) in [
            (ViewportSize::new(100, 30), 74_usize),
            (ViewportSize::new(80, 24), 78_usize),
        ] {
            let view = render_turn_screen(&obs, &st, PassKind::SubPassA, None, vp);
            let Some(center_panel) = view.zone(ViewZoneId::CenterTabs) else {
                panic!("missing CenterTabs at {vp:?}");
            };
            for row in &center_panel.rows {
                let txt = row.plain_text();
                assert!(
                    txt.chars().count() <= max_logical_w,
                    "CenterTabs row at {vp:?} exceeded {max_logical_w} cols ({}): {txt}",
                    txt.chars().count()
                );
            }
            let prefix = render::center_tab_prefix_len(&obs, &st, None, vp);
            assert!(prefix > 5);
        }

        let vp_80 = ViewportSize::new(80, 24);
        let curtain_unarmed = curtain_view(
            TableId(202_611),
            Turn(4),
            PassKind::SubPassB,
            Seat(0),
            vp_80,
            false,
            CurtainPinPrompt::default(),
        );
        let Some(curtain_panel) = curtain_unarmed.zone(ViewZoneId::SingleFull) else {
            panic!("missing curtain panel");
        };
        for row in &curtain_panel.rows {
            let txt = row.plain_text();
            assert!(
                txt.chars().count() <= 74,
                "curtain row > 74 cols ({}): {txt}",
                txt.chars().count()
            );
        }
        assert!(
            curtain_unarmed
                .plain_text()
                .contains("= PRIVACY CURTAIN — press [Space] then [Enter] to reveal seat screen")
        );

        let neutral = neutral_session_view(
            TableId(202_611),
            Turn(4),
            TurnPhase::AwaitingMandateReveal,
            PassKind::SubPassB,
            false,
            false,
            vp_80,
        );
        let Some(neutral_panel) = neutral.zone(ViewZoneId::SingleFull) else {
            panic!("missing neutral panel");
        };
        for row in &neutral_panel.rows {
            let txt = row.plain_text();
            assert!(
                txt.chars().count() <= 78,
                "neutral row > 78 cols ({}): {txt}",
                txt.chars().count()
            );
        }
        assert!(
            neutral.plain_text().contains(
                "Table #202611 | Turn 4 | Phase: AwaitingMandateReveal | Pass: Sub-Pass B"
            )
        );
    }
}
