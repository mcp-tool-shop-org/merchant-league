use alloc::vec;
use alloc::vec::Vec;

use league_seat_types::{
    AssetId, BundleDraftAction, CommodityDisplayMap, ContractDeliveryOrder,
    CounterpartyAssumptions, HARD_TURN_CAP, HumanWhatIfRequest, PreviewTieMode, SeatIntent,
    SeatKeyCode, SeatKeyEvent, SeatObservation, Units, ViewportSize, WhisperDraftPayload,
};

use crate::render::{
    center_tab_active_row_and_total, chronicle_modal_total_rows, end_of_season_total_rows,
    help_modal_total_rows, ledger_drawer_total_rows, private_drawer_total_rows_for_viewport,
    public_ledger_total_rows,
};
use crate::state::{
    ALL_DIPLOMATIC_INTENTS, ALL_MARKET_KINDS, BundleComposerFields, BundleSection, CenterTab,
    FocusZone, MarketActionKind, MarketComposerFields, SeatUiState, visible_bundle_sections,
};

fn is_wide_viewport(vp: ViewportSize) -> bool {
    vp.width >= 100 && vp.height >= 30
}

fn ledger_inner_height(vp: ViewportSize) -> usize {
    if is_wide_viewport(vp) {
        usize::from(vp.height.saturating_sub(9)).max(1)
    } else {
        3
    }
}

fn drawer_inner_height(vp: ViewportSize) -> usize {
    ledger_inner_height(vp)
}

fn center_body_height(vp: ViewportSize) -> usize {
    let (inner_w, inner_h) = if is_wide_viewport(vp) {
        (
            ((usize::from(vp.width) * 44) / 100).saturating_sub(2),
            usize::from(vp.height.saturating_sub(9)).max(1),
        )
    } else {
        (
            usize::from(vp.width).saturating_sub(2),
            usize::from(vp.height.saturating_sub(19)).max(1),
        )
    };
    let chip_widths = [23_usize, 31, 20, 20];
    let mut lines = 1_usize;
    let mut line_w = 0_usize;
    for cw in chip_widths {
        let sep = if line_w > 0 { 3 } else { 0 };
        if line_w > 0 && line_w + sep + cw > inner_w && lines < inner_h {
            lines += 1;
            line_w = 0;
        }
        if line_w > 0 {
            line_w += 3;
        }
        line_w += cw;
    }
    inner_h.saturating_sub(lines.min(inner_h)).max(1)
}

fn ensure_row_visible(row: usize, scroll: &mut usize, view_rows: usize, total: usize) {
    let max_off = total.saturating_sub(1);
    let vr = view_rows.max(1);
    let target = row.min(max_off);
    if target < *scroll {
        *scroll = target;
    } else if target >= *scroll + vr {
        *scroll = target + 1 - vr;
    }
    *scroll = (*scroll).min(max_off);
}

fn sync_public_scroll(
    ledger_idx: usize,
    public_scroll: &mut usize,
    table_len: usize,
    inner_h: usize,
    total: usize,
) {
    let max_off = total.saturating_sub(1);
    let r = ledger_idx.min(max_off);
    if r < table_len {
        let data_cap = inner_h.saturating_sub(1).max(1);
        if r < *public_scroll {
            *public_scroll = r;
        } else if r >= *public_scroll + data_cap {
            *public_scroll = r + 1 - data_cap;
        }
    } else {
        if *public_scroll < table_len {
            *public_scroll = table_len;
        }
        if r < *public_scroll {
            *public_scroll = r;
        } else if r >= *public_scroll + inner_h.max(1) {
            *public_scroll = r + 1 - inner_h.max(1);
        }
    }
    *public_scroll = (*public_scroll).min(max_off);
}

pub(crate) fn apply_seat_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    if state.chronicle_open {
        return handle_chronicle_key(obs, state, viewport, key);
    }
    if state.ledger_drawer_open {
        return handle_ledger_drawer_key(state, viewport, key);
    }
    if state.help_open {
        return handle_help_modal_key(state, viewport, key);
    }
    if state.whisper_edit_active {
        return handle_whisper_text_key(state, key);
    }
    if state.composer_edit_active {
        return handle_composer_text_key(obs, state, key);
    }
    if state.notes_edit_active {
        return handle_notes_text_key(state, key);
    }

    if state.screen_reader && matches!(key.code, SeatKeyCode::PageUp | SeatKeyCode::PageDown) {
        let step = usize::from(viewport.height.saturating_sub(4)).max(4);
        if key.code == SeatKeyCode::PageUp {
            state.screen_reader_scroll = state.screen_reader_scroll.saturating_sub(step);
        } else {
            let total_rows = crate::render::screen_reader_target_and_total(obs, state).1;
            scroll_down_clamped(
                &mut state.screen_reader_scroll,
                step,
                total_rows.saturating_sub(1),
            );
        }
        return None;
    }

    let sr_nav_key = state.screen_reader
        && matches!(
            key.code,
            SeatKeyCode::Up
                | SeatKeyCode::Down
                | SeatKeyCode::Home
                | SeatKeyCode::Tab
                | SeatKeyCode::BackTab
                | SeatKeyCode::F(6)
                | SeatKeyCode::Char('[' | ']' | '1' | '2' | '3' | '4')
        );
    let prev_sr_target = if sr_nav_key {
        Some(crate::render::screen_reader_target_and_total(obs, state).0)
    } else {
        None
    };

    let intent = apply_seat_key_body(obs, state, commodities, viewport, key);

    if let Some(prev_target) = prev_sr_target {
        let (target_row, total_rows) = crate::render::screen_reader_target_and_total(obs, state);
        let vis_rows = usize::from(viewport.height.saturating_sub(2)).max(1);
        if key.code == SeatKeyCode::Home {
            state.screen_reader_scroll = 0;
        } else if target_row != prev_target
            || matches!(
                key.code,
                SeatKeyCode::Tab
                    | SeatKeyCode::BackTab
                    | SeatKeyCode::F(6)
                    | SeatKeyCode::Char('[' | ']' | '1' | '2' | '3' | '4')
            )
        {
            ensure_row_visible(
                target_row,
                &mut state.screen_reader_scroll,
                vis_rows,
                total_rows,
            );
        } else if key.code == SeatKeyCode::Up {
            state.screen_reader_scroll = state.screen_reader_scroll.saturating_sub(1);
        } else if key.code == SeatKeyCode::Down {
            state.screen_reader_scroll = state
                .screen_reader_scroll
                .saturating_add(1)
                .min(total_rows.saturating_sub(1));
        }
    }

    intent
}

fn apply_seat_key_body(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    if key.is_repeat {
        return match key.code {
            SeatKeyCode::Char('1') => {
                state.active_tab = CenterTab::MarketAndContracts;
                state.selection.focus_zone = FocusZone::CenterTabs;
                None
            }
            SeatKeyCode::Char('2') => {
                state.active_tab = CenterTab::WorkshopDealsPolitics;
                state.selection.focus_zone = FocusZone::CenterTabs;
                clamp_bundle_section_idx(obs, state);
                None
            }
            SeatKeyCode::Char('3') => {
                state.active_tab = CenterTab::WhatIfSandbox;
                state.selection.focus_zone = FocusZone::CenterTabs;
                None
            }
            SeatKeyCode::Char('4') => {
                state.active_tab = CenterTab::DiplomaticDesk;
                state.selection.focus_zone = FocusZone::CenterTabs;
                None
            }
            SeatKeyCode::Tab => {
                state.active_tab = state.active_tab.cycle(true);
                state.selection.focus_zone = FocusZone::CenterTabs;
                clamp_bundle_section_idx(obs, state);
                None
            }
            SeatKeyCode::BackTab => {
                state.active_tab = state.active_tab.cycle(false);
                state.selection.focus_zone = FocusZone::CenterTabs;
                clamp_bundle_section_idx(obs, state);
                None
            }
            SeatKeyCode::F(6) => {
                state.selection.focus_zone = state.selection.focus_zone.next();
                None
            }
            SeatKeyCode::Char('q')
            | SeatKeyCode::Esc
            | SeatKeyCode::Char('c')
            | SeatKeyCode::Char('d')
            | SeatKeyCode::Char('l')
            | SeatKeyCode::Char('L')
            | SeatKeyCode::Char('r')
            | SeatKeyCode::Char('v')
            | SeatKeyCode::Char('?')
            | SeatKeyCode::F(1)
            | SeatKeyCode::F(2)
            | SeatKeyCode::F(3)
            | SeatKeyCode::Char('t')
            | SeatKeyCode::Char('w')
            | SeatKeyCode::Char('e')
            | SeatKeyCode::Char('n')
            | SeatKeyCode::Char('p') => None,
            _ => dispatch_focused_zone_key(obs, state, commodities, viewport, key),
        };
    }

    match key.code {
        SeatKeyCode::Char('c') if key.modifiers.ctrl => Some(SeatIntent::quit()),
        SeatKeyCode::Char('q') | SeatKeyCode::Esc => Some(SeatIntent::quit()),
        SeatKeyCode::Char('l') | SeatKeyCode::Char('L') if key.modifiers.ctrl => {
            Some(SeatIntent::lock_and_hand_off())
        }
        SeatKeyCode::Char('r') | SeatKeyCode::F(2) => {
            state.set_chronicle_open(true);
            clamp_chronicle_idx(obs, state);
            Some(SeatIntent::open_chronicle_modal())
        }
        SeatKeyCode::Char('v') | SeatKeyCode::F(3) => {
            state.set_ledger_drawer_open(true);
            Some(SeatIntent::open_ledger_drawer())
        }
        SeatKeyCode::Char('?') | SeatKeyCode::F(1) => {
            state.set_help_open(true);
            Some(SeatIntent::open_help_modal())
        }
        SeatKeyCode::Char('c') => {
            state.plain_codes = !state.plain_codes;
            None
        }
        SeatKeyCode::Char('d') => {
            state.toggle_resume_digest();
            None
        }
        SeatKeyCode::Home if state.screen_reader => {
            state.screen_reader_scroll = 0;
            dispatch_focused_zone_key(obs, state, commodities, viewport, key)
        }
        SeatKeyCode::Char('1') => {
            state.active_tab = CenterTab::MarketAndContracts;
            state.selection.focus_zone = FocusZone::CenterTabs;
            None
        }
        SeatKeyCode::Char('2') => {
            state.active_tab = CenterTab::WorkshopDealsPolitics;
            state.selection.focus_zone = FocusZone::CenterTabs;
            clamp_bundle_section_idx(obs, state);
            None
        }
        SeatKeyCode::Char('3') => {
            state.active_tab = CenterTab::WhatIfSandbox;
            state.selection.focus_zone = FocusZone::CenterTabs;
            None
        }
        SeatKeyCode::Char('4') => {
            state.active_tab = CenterTab::DiplomaticDesk;
            state.selection.focus_zone = FocusZone::CenterTabs;
            None
        }
        SeatKeyCode::Tab => {
            state.active_tab = state.active_tab.cycle(true);
            state.selection.focus_zone = FocusZone::CenterTabs;
            clamp_bundle_section_idx(obs, state);
            None
        }
        SeatKeyCode::BackTab => {
            state.active_tab = state.active_tab.cycle(false);
            state.selection.focus_zone = FocusZone::CenterTabs;
            clamp_bundle_section_idx(obs, state);
            None
        }
        SeatKeyCode::F(6) => {
            state.selection.focus_zone = state.selection.focus_zone.next();
            None
        }
        SeatKeyCode::Char('e') => {
            if state.active_tab == CenterTab::DiplomaticDesk {
                state.whisper_edit_active = true;
            } else {
                state.composer_edit_active = true;
            }
            state.selection.focus_zone = FocusZone::CenterTabs;
            None
        }
        SeatKeyCode::Char('n') => {
            state.notes_edit_active = true;
            state.selection.focus_zone = FocusZone::PrivateDrawer;
            None
        }
        SeatKeyCode::Char('p') => {
            state.active_tab = CenterTab::WhatIfSandbox;
            state.selection.focus_zone = FocusZone::CenterTabs;
            Some(SeatIntent::request_what_if(build_what_if_request(
                obs, state,
            )))
        }
        _ => dispatch_focused_zone_key(obs, state, commodities, viewport, key),
    }
}

fn scroll_down_clamped(scroll: &mut usize, delta: usize, max_scroll: usize) {
    *scroll = scroll.saturating_add(delta).min(max_scroll);
}

fn apply_modal_scroll_key(
    scroll: &mut usize,
    max_scroll: usize,
    page_step: usize,
    code: SeatKeyCode,
) -> bool {
    match code {
        SeatKeyCode::Up => {
            *scroll = scroll.saturating_sub(1);
            true
        }
        SeatKeyCode::Down => {
            scroll_down_clamped(scroll, 1, max_scroll);
            true
        }
        SeatKeyCode::PageUp => {
            *scroll = scroll.saturating_sub(page_step.max(1));
            true
        }
        SeatKeyCode::PageDown => {
            scroll_down_clamped(scroll, page_step.max(1), max_scroll);
            true
        }
        SeatKeyCode::Home => {
            *scroll = 0;
            true
        }
        _ => false,
    }
}

fn handle_chronicle_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let body_rows = chronicle_modal_total_rows(obs, state);
    let page_step = if state.screen_reader {
        usize::from(viewport.height.saturating_sub(4)).max(4)
    } else {
        6
    };
    let max_scroll = if state.screen_reader {
        // Linear screen-reader view prepends `"=== ACTIVE MODAL: ... ==="` above `body_rows`.
        body_rows
    } else {
        body_rows.saturating_sub(1)
    };
    if apply_modal_scroll_key(
        if state.screen_reader {
            &mut state.screen_reader_scroll
        } else {
            &mut state.chronicle_scroll
        },
        max_scroll,
        page_step,
        key.code,
    ) {
        return None;
    }
    match key.code {
        SeatKeyCode::Char('c') if !key.is_repeat && key.modifiers.ctrl => Some(SeatIntent::quit()),
        SeatKeyCode::Char('l') | SeatKeyCode::Char('L') if !key.is_repeat && key.modifiers.ctrl => {
            state.set_chronicle_open(false);
            Some(SeatIntent::lock_and_hand_off())
        }
        SeatKeyCode::Esc | SeatKeyCode::Char('q') | SeatKeyCode::Char('r') | SeatKeyCode::F(2)
            if !key.is_repeat =>
        {
            state.set_chronicle_open(false);
            Some(SeatIntent::close_chronicle_modal())
        }
        SeatKeyCode::Left | SeatKeyCode::Char('[') => {
            state.chronicle_receipt_idx = state.chronicle_receipt_idx.saturating_sub(1);
            state.chronicle_scroll = 0;
            if state.screen_reader {
                state.screen_reader_scroll = 0;
            }
            None
        }
        SeatKeyCode::Right | SeatKeyCode::Char(']') => {
            let max_idx = obs.public_receipts.len().saturating_sub(1);
            state.chronicle_receipt_idx = (state.chronicle_receipt_idx + 1).min(max_idx);
            state.chronicle_scroll = 0;
            if state.screen_reader {
                state.screen_reader_scroll = 0;
            }
            None
        }
        SeatKeyCode::Char('c') if !key.is_repeat => {
            state.plain_codes = !state.plain_codes;
            None
        }
        _ => None,
    }
}

fn handle_ledger_drawer_key(
    state: &mut SeatUiState,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let body_rows = ledger_drawer_total_rows(state);
    let page_step = if state.screen_reader {
        usize::from(viewport.height.saturating_sub(4)).max(4)
    } else {
        6
    };
    let max_scroll = if state.screen_reader {
        // Linear screen-reader view prepends `"=== ACTIVE MODAL: ... ==="` above `body_rows`.
        body_rows
    } else {
        body_rows.saturating_sub(1)
    };
    if apply_modal_scroll_key(
        if state.screen_reader {
            &mut state.screen_reader_scroll
        } else {
            &mut state.ledger_drawer_scroll
        },
        max_scroll,
        page_step,
        key.code,
    ) {
        return None;
    }
    match key.code {
        SeatKeyCode::Char('c') if !key.is_repeat && key.modifiers.ctrl => Some(SeatIntent::quit()),
        SeatKeyCode::Char('l') | SeatKeyCode::Char('L') if !key.is_repeat && key.modifiers.ctrl => {
            state.set_ledger_drawer_open(false);
            Some(SeatIntent::lock_and_hand_off())
        }
        SeatKeyCode::Esc | SeatKeyCode::Char('q') | SeatKeyCode::Char('v') | SeatKeyCode::F(3)
            if !key.is_repeat =>
        {
            state.set_ledger_drawer_open(false);
            Some(SeatIntent::close_ledger_drawer())
        }
        _ => None,
    }
}

fn handle_help_modal_key(
    state: &mut SeatUiState,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let body_rows = help_modal_total_rows();
    let page_step = if state.screen_reader {
        usize::from(viewport.height.saturating_sub(4)).max(4)
    } else {
        6
    };
    let max_scroll = if state.screen_reader {
        // Linear screen-reader view prepends `"=== ACTIVE MODAL: KEYBINDINGS & HELP ==="` above `body_rows`.
        body_rows
    } else {
        body_rows.saturating_sub(1)
    };
    if apply_modal_scroll_key(
        if state.screen_reader {
            &mut state.screen_reader_scroll
        } else {
            &mut state.help_scroll
        },
        max_scroll,
        page_step,
        key.code,
    ) {
        return None;
    }
    match key.code {
        SeatKeyCode::Char('c') if !key.is_repeat && key.modifiers.ctrl => Some(SeatIntent::quit()),
        SeatKeyCode::Char('l') | SeatKeyCode::Char('L') if !key.is_repeat && key.modifiers.ctrl => {
            state.set_help_open(false);
            Some(SeatIntent::lock_and_hand_off())
        }
        SeatKeyCode::Esc | SeatKeyCode::Char('q') | SeatKeyCode::Char('?') | SeatKeyCode::F(1)
            if !key.is_repeat =>
        {
            state.set_help_open(false);
            Some(SeatIntent::close_help_modal())
        }
        _ => None,
    }
}

fn handle_whisper_text_key(state: &mut SeatUiState, key: SeatKeyEvent) -> Option<SeatIntent> {
    match key.code {
        SeatKeyCode::Char('c') if key.modifiers.ctrl && !key.is_repeat => Some(SeatIntent::quit()),
        SeatKeyCode::Char('u') | SeatKeyCode::Char('U') if key.modifiers.ctrl => {
            state.whisper_draft.clear();
            None
        }
        SeatKeyCode::Esc | SeatKeyCode::Enter if !key.is_repeat => {
            state.whisper_edit_active = false;
            None
        }
        SeatKeyCode::Backspace => {
            state.whisper_draft.pop();
            None
        }
        SeatKeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
            if state.whisper_draft.chars().count() < 4_096 {
                state.whisper_draft.push(ch);
            }
            None
        }
        _ => None,
    }
}

fn push_bounded_char(draft: &mut alloc::string::String, max_len: usize, ch: char) {
    if !ch.is_control() && draft.chars().count() < max_len {
        draft.push(ch);
    }
}

fn handle_composer_text_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    match key.code {
        SeatKeyCode::Char('c') if key.modifiers.ctrl && !key.is_repeat => Some(SeatIntent::quit()),
        SeatKeyCode::Esc if !key.is_repeat => {
            state.composer_edit_active = false;
            None
        }
        SeatKeyCode::Enter if !key.is_repeat => {
            apply_composer_draft_overrides(obs, state);
            state.composer_edit_active = false;
            None
        }
        SeatKeyCode::Backspace => {
            state.composer_draft.pop();
            None
        }
        SeatKeyCode::Char(ch) if !key.modifiers.ctrl => {
            push_bounded_char(&mut state.composer_draft, 120, ch);
            None
        }
        _ => None,
    }
}

fn handle_notes_text_key(state: &mut SeatUiState, key: SeatKeyEvent) -> Option<SeatIntent> {
    match key.code {
        SeatKeyCode::Char('c') if key.modifiers.ctrl && !key.is_repeat => Some(SeatIntent::quit()),
        SeatKeyCode::Esc | SeatKeyCode::Enter if !key.is_repeat => {
            state.notes_edit_active = false;
            None
        }
        SeatKeyCode::Backspace => {
            state.notes_draft.pop();
            None
        }
        SeatKeyCode::Char(ch) if !key.modifiers.ctrl => {
            push_bounded_char(&mut state.notes_draft, 240, ch);
            None
        }
        _ => None,
    }
}

fn dispatch_focused_zone_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    match state.selection.focus_zone {
        FocusZone::PublicLedger => {
            let total = public_ledger_total_rows(obs, state, commodities, viewport);
            let t_len = obs.seats.len();
            let ih = ledger_inner_height(viewport);
            let max_idx = total.saturating_sub(1);
            match key.code {
                SeatKeyCode::Up => {
                    state.selection.ledger_row_idx =
                        state.selection.ledger_row_idx.saturating_sub(1);
                    sync_public_scroll(
                        state.selection.ledger_row_idx,
                        &mut state.public_scroll,
                        t_len,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::Down => {
                    state.selection.ledger_row_idx = state
                        .selection
                        .ledger_row_idx
                        .saturating_add(1)
                        .min(max_idx);
                    sync_public_scroll(
                        state.selection.ledger_row_idx,
                        &mut state.public_scroll,
                        t_len,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::PageUp => {
                    state.selection.ledger_row_idx =
                        state.selection.ledger_row_idx.saturating_sub(ih.max(1));
                    sync_public_scroll(
                        state.selection.ledger_row_idx,
                        &mut state.public_scroll,
                        t_len,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::PageDown => {
                    state.selection.ledger_row_idx = state
                        .selection
                        .ledger_row_idx
                        .saturating_add(ih.max(1))
                        .min(max_idx);
                    sync_public_scroll(
                        state.selection.ledger_row_idx,
                        &mut state.public_scroll,
                        t_len,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::Home => {
                    state.public_scroll = 0;
                    state.selection.ledger_row_idx = 0;
                }
                _ => {}
            }
            None
        }
        FocusZone::PrivateDrawer => {
            let total = private_drawer_total_rows_for_viewport(obs, state, commodities, viewport);
            let ih = drawer_inner_height(viewport);
            let max_idx = total.saturating_sub(1);
            match key.code {
                SeatKeyCode::Up => {
                    state.selection.drawer_row_idx =
                        state.selection.drawer_row_idx.saturating_sub(1);
                    ensure_row_visible(
                        state.selection.drawer_row_idx,
                        &mut state.drawer_scroll,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::Down => {
                    state.selection.drawer_row_idx = state
                        .selection
                        .drawer_row_idx
                        .saturating_add(1)
                        .min(max_idx);
                    ensure_row_visible(
                        state.selection.drawer_row_idx,
                        &mut state.drawer_scroll,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::PageUp => {
                    state.selection.drawer_row_idx =
                        state.selection.drawer_row_idx.saturating_sub(ih.max(1));
                    ensure_row_visible(
                        state.selection.drawer_row_idx,
                        &mut state.drawer_scroll,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::PageDown => {
                    state.selection.drawer_row_idx = state
                        .selection
                        .drawer_row_idx
                        .saturating_add(ih.max(1))
                        .min(max_idx);
                    ensure_row_visible(
                        state.selection.drawer_row_idx,
                        &mut state.drawer_scroll,
                        ih,
                        total,
                    );
                }
                SeatKeyCode::Home => {
                    state.drawer_scroll = 0;
                    state.selection.drawer_row_idx = 0;
                }
                _ => {}
            }
            None
        }
        FocusZone::CenterTabs => match state.active_tab {
            CenterTab::MarketAndContracts => {
                handle_market_tab_key(obs, state, commodities, viewport, key)
            }
            CenterTab::WorkshopDealsPolitics => {
                handle_bundle_tab_key(obs, state, commodities, viewport, key)
            }
            CenterTab::WhatIfSandbox => {
                handle_what_if_tab_key(obs, state, commodities, viewport, key)
            }
            CenterTab::DiplomaticDesk => {
                handle_diplomatic_tab_key(obs, state, commodities, viewport, key)
            }
        },
    }
}

fn handle_market_tab_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let kind_len = ALL_MARKET_KINDS.len();
    let kind = ALL_MARKET_KINDS[state.selection.market_kind_idx % kind_len];
    let field_count = market_field_count(kind);
    let n = obs.spec.seat_count.max(1);
    let bh = center_body_height(viewport);

    match key.code {
        SeatKeyCode::Char('[') => {
            state.selection.market_kind_idx =
                (state.selection.market_kind_idx + kind_len - 1) % kind_len;
            state.selection.market_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Char(']') => {
            state.selection.market_kind_idx = (state.selection.market_kind_idx + 1) % kind_len;
            state.selection.market_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Up => {
            if state.selection.market_field_idx == 0 {
                state.center_scroll = state.center_scroll.saturating_sub(1);
            } else {
                state.selection.market_field_idx -= 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            }
            None
        }
        SeatKeyCode::Down => {
            if state.selection.market_field_idx + 1 < field_count {
                state.selection.market_field_idx += 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            } else {
                let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
                scroll_down_clamped(&mut state.center_scroll, 1, total.saturating_sub(1));
            }
            None
        }
        SeatKeyCode::PageUp => {
            state.center_scroll = state.center_scroll.saturating_sub(bh.max(1));
            None
        }
        SeatKeyCode::PageDown => {
            let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
            state.center_scroll = state
                .center_scroll
                .saturating_add(bh.max(1))
                .min(total.saturating_sub(1));
            None
        }
        SeatKeyCode::Home => {
            state.selection.market_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Left | SeatKeyCode::Char('-') => {
            adjust_market_field(
                &mut state.market_fields,
                kind,
                state.selection.market_field_idx,
                -1,
                n,
                obs.turn,
            );
            None
        }
        SeatKeyCode::Right
        | SeatKeyCode::Char('+')
        | SeatKeyCode::Char('=')
        | SeatKeyCode::Char(' ') => {
            adjust_market_field(
                &mut state.market_fields,
                kind,
                state.selection.market_field_idx,
                1,
                n,
                obs.turn,
            );
            None
        }
        SeatKeyCode::Enter if !key.is_repeat => {
            if obs.cancel_locked && kind == MarketActionKind::CancelOffer {
                return None;
            }
            Some(SeatIntent::submit_market_action(
                state.market_fields.build_action(obs, kind),
            ))
        }
        _ => None,
    }
}

fn handle_bundle_tab_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let sections = visible_bundle_sections(obs.turn);
    let sec_len = sections.len().max(1);
    let sec_idx = state.selection.bundle_section_idx % sec_len;
    state.selection.bundle_section_idx = sec_idx;
    let section = sections[sec_idx];
    let field_count = bundle_field_count(section);
    let n = obs.spec.seat_count.max(1);
    let bh = center_body_height(viewport);

    match key.code {
        SeatKeyCode::Char('[') => {
            state.selection.bundle_section_idx = (sec_idx + sec_len - 1) % sec_len;
            state.selection.bundle_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Char(']') => {
            state.selection.bundle_section_idx = (sec_idx + 1) % sec_len;
            state.selection.bundle_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Up => {
            if state.selection.bundle_field_idx == 0 {
                state.center_scroll = state.center_scroll.saturating_sub(1);
            } else {
                state.selection.bundle_field_idx -= 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            }
            None
        }
        SeatKeyCode::Down => {
            if state.selection.bundle_field_idx + 1 < field_count {
                state.selection.bundle_field_idx += 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            } else {
                let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
                scroll_down_clamped(&mut state.center_scroll, 1, total.saturating_sub(1));
            }
            None
        }
        SeatKeyCode::PageUp => {
            state.center_scroll = state.center_scroll.saturating_sub(bh.max(1));
            None
        }
        SeatKeyCode::PageDown => {
            let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
            state.center_scroll = state
                .center_scroll
                .saturating_add(bh.max(1))
                .min(total.saturating_sub(1));
            None
        }
        SeatKeyCode::Home => {
            state.selection.bundle_field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Left | SeatKeyCode::Char('-') => {
            adjust_bundle_field(
                &mut state.bundle_fields,
                section,
                state.selection.bundle_field_idx,
                -1,
                BundleFieldContext {
                    seat_count: n,
                    turn: obs.turn,
                    recipe_count: obs
                        .spec
                        .seats
                        .get(usize::from(obs.seat))
                        .map_or(1, |c| c.converters.len()),
                    project_count: obs.spec.projects.len(),
                },
            );
            None
        }
        SeatKeyCode::Right
        | SeatKeyCode::Char('+')
        | SeatKeyCode::Char('=')
        | SeatKeyCode::Char(' ') => {
            adjust_bundle_field(
                &mut state.bundle_fields,
                section,
                state.selection.bundle_field_idx,
                1,
                BundleFieldContext {
                    seat_count: n,
                    turn: obs.turn,
                    recipe_count: obs
                        .spec
                        .seats
                        .get(usize::from(obs.seat))
                        .map_or(1, |c| c.converters.len()),
                    project_count: obs.spec.projects.len(),
                },
            );
            None
        }
        SeatKeyCode::Enter if !key.is_repeat => Some(SeatIntent::update_bundle(
            state.bundle_fields.build_stage_op(obs, section),
        )),
        SeatKeyCode::Delete | SeatKeyCode::Backspace if !key.is_repeat => Some(
            SeatIntent::update_bundle(state.bundle_fields.build_clear_op(section)),
        ),
        SeatKeyCode::Char('X') if !key.is_repeat => {
            Some(SeatIntent::update_bundle(BundleDraftAction::ClearAll))
        }
        _ => None,
    }
}

fn handle_what_if_tab_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let offer_ids: Vec<u64> = obs
        .offers
        .values()
        .filter(|o| o.maker != obs.seat)
        .map(|o| o.offer_id)
        .collect();
    let check_ids: Vec<u64> = obs.checks.keys().copied().collect();
    let row_total = 5 + offer_ids.len() + check_ids.len();
    let bh = center_body_height(viewport);

    match key.code {
        SeatKeyCode::Up => {
            if state.selection.what_if_row_idx == 0 {
                state.center_scroll = state.center_scroll.saturating_sub(1);
            } else {
                state.selection.what_if_row_idx -= 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            }
            None
        }
        SeatKeyCode::Down => {
            if state.selection.what_if_row_idx + 1 < row_total {
                state.selection.what_if_row_idx += 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            } else {
                let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
                scroll_down_clamped(&mut state.center_scroll, 1, total.saturating_sub(1));
            }
            None
        }
        SeatKeyCode::PageUp => {
            state.center_scroll = state.center_scroll.saturating_sub(bh.max(1));
            None
        }
        SeatKeyCode::PageDown => {
            let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
            state.center_scroll = state
                .center_scroll
                .saturating_add(bh.max(1))
                .min(total.saturating_sub(1));
            None
        }
        SeatKeyCode::Home => {
            state.selection.what_if_row_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Left
        | SeatKeyCode::Right
        | SeatKeyCode::Char(' ')
        | SeatKeyCode::Char('+')
        | SeatKeyCode::Char('-')
        | SeatKeyCode::Char('=') => {
            toggle_what_if_row(obs, state, &offer_ids, &check_ids);
            None
        }
        SeatKeyCode::Enter if !key.is_repeat => Some(SeatIntent::request_what_if(
            build_what_if_request(obs, state),
        )),
        _ => None,
    }
}

fn handle_diplomatic_tab_key(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    commodities: Option<&CommodityDisplayMap>,
    viewport: ViewportSize,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    let bh = center_body_height(viewport);
    let kind_len = ALL_DIPLOMATIC_INTENTS.len();
    let field_count = 5_usize;
    let n = obs.spec.seat_count.max(2);

    match key.code {
        SeatKeyCode::Char('u') | SeatKeyCode::Char('U') if key.modifiers.ctrl => {
            state.whisper_draft.clear();
            None
        }
        SeatKeyCode::Char('[') => {
            state.whisper_fields.intent_idx =
                (state.whisper_fields.intent_idx + kind_len - 1) % kind_len;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Char(']') => {
            state.whisper_fields.intent_idx = (state.whisper_fields.intent_idx + 1) % kind_len;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Char('w') if !key.is_repeat && !key.modifiers.ctrl => {
            state.whisper_edit_active = true;
            None
        }
        SeatKeyCode::Char('t') if !key.is_repeat && !key.modifiers.ctrl => {
            Some(SeatIntent::release_whisper_tick())
        }
        SeatKeyCode::Up => {
            if state.whisper_fields.field_idx == 0 {
                state.center_scroll = state.center_scroll.saturating_sub(1);
            } else {
                state.whisper_fields.field_idx -= 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            }
            None
        }
        SeatKeyCode::Down => {
            if state.whisper_fields.field_idx + 1 < field_count {
                state.whisper_fields.field_idx += 1;
                let (target_row, total) =
                    center_tab_active_row_and_total(obs, state, commodities, viewport);
                ensure_row_visible(target_row, &mut state.center_scroll, bh, total);
            } else {
                let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
                scroll_down_clamped(&mut state.center_scroll, 1, total.saturating_sub(1));
            }
            None
        }
        SeatKeyCode::PageUp => {
            state.center_scroll = state.center_scroll.saturating_sub(bh.max(1));
            None
        }
        SeatKeyCode::PageDown => {
            let (_, total) = center_tab_active_row_and_total(obs, state, commodities, viewport);
            state.center_scroll = state
                .center_scroll
                .saturating_add(bh.max(1))
                .min(total.saturating_sub(1));
            None
        }
        SeatKeyCode::Home => {
            state.whisper_fields.field_idx = 0;
            state.center_scroll = 0;
            None
        }
        SeatKeyCode::Left | SeatKeyCode::Char('-') => {
            adjust_diplomatic_field(&mut state.whisper_fields, obs.seat, n, -1);
            None
        }
        SeatKeyCode::Right
        | SeatKeyCode::Char('+')
        | SeatKeyCode::Char('=')
        | SeatKeyCode::Char(' ') => {
            adjust_diplomatic_field(&mut state.whisper_fields, obs.seat, n, 1);
            None
        }
        SeatKeyCode::Enter if !key.is_repeat => {
            let recipient_seat = state.whisper_fields.resolved_recipient(obs);
            let header = state.whisper_fields.build_header(obs);
            Some(SeatIntent::send_whisper(WhisperDraftPayload {
                recipient_seat,
                header,
                body: state.whisper_draft.clone(),
            }))
        }
        _ => None,
    }
}

fn adjust_diplomatic_field(
    f: &mut crate::state::WhisperComposerFields,
    self_seat: u8,
    seat_count: u8,
    delta: i8,
) {
    let step = delta >= 0;
    let n = seat_count.max(2);
    match f.field_idx {
        0 => {
            let mut next = if step {
                (f.recipient_seat + 1) % n
            } else {
                (f.recipient_seat + n - 1) % n
            };
            if next == self_seat {
                next = if step {
                    (next + 1) % n
                } else {
                    (next + n - 1) % n
                };
            }
            f.recipient_seat = next;
        }
        1 => {
            f.side_buy = !f.side_buy;
            f.good_idx = if step {
                (f.good_idx + 1) % n
            } else {
                (f.good_idx + n - 1) % n
            };
        }
        2 => {
            f.whole_units = if step {
                f.whole_units.saturating_add(1).min(50)
            } else {
                f.whole_units.saturating_sub(1).max(1)
            };
            f.swap_units = if step {
                f.swap_units.saturating_add(500).min(20_000)
            } else {
                f.swap_units.saturating_sub(500).max(500)
            };
        }
        3 => {
            f.price_cred = if step {
                f.price_cred.saturating_add(200).min(20_000)
            } else {
                f.price_cred.saturating_sub(200).max(200)
            };
            f.amount_cred = if step {
                f.amount_cred.saturating_add(500).min(50_000)
            } else {
                f.amount_cred.saturating_sub(500).max(500)
            };
        }
        _ => {
            f.honor_weight = if step {
                f.honor_weight.saturating_add(50).min(5_000)
            } else {
                f.honor_weight.saturating_sub(50)
            };
        }
    }
}

fn toggle_what_if_row(
    obs: &SeatObservation,
    state: &mut SeatUiState,
    offer_ids: &[u64],
    check_ids: &[u64],
) {
    let row = state.selection.what_if_row_idx;
    match row {
        0 => {
            state.tie_mode = match state.tie_mode {
                PreviewTieMode::NeutralSeed => PreviewTieMode::PessimisticForSeat,
                PreviewTieMode::PessimisticForSeat => PreviewTieMode::NeutralSeed,
            };
        }
        1 => state.include_draft_market_action = !state.include_draft_market_action,
        2 => state.assume_cosign_swaps = !state.assume_cosign_swaps,
        3 => state.assume_cosign_dual_escrows = !state.assume_cosign_dual_escrows,
        4 => state.assume_peer_deliveries = !state.assume_peer_deliveries,
        _ => {
            let offset = row - 5;
            if offset < offer_ids.len() {
                if !obs.cancel_locked {
                    toggle_u64(&mut state.assumed_cancelled_offer_ids, offer_ids[offset]);
                }
            } else {
                let cidx = offset - offer_ids.len();
                if let Some(&cid) = check_ids.get(cidx) {
                    toggle_u64(&mut state.assumed_bounced_check_ids, cid);
                }
            }
        }
    }
}

fn toggle_u64(items: &mut Vec<u64>, target: u64) {
    if let Some(pos) = items.iter().position(|&id| id == target) {
        items.remove(pos);
    } else {
        items.push(target);
    }
}

pub(crate) fn build_what_if_request(
    obs: &SeatObservation,
    state: &SeatUiState,
) -> HumanWhatIfRequest {
    let kind = ALL_MARKET_KINDS[state.selection.market_kind_idx % ALL_MARKET_KINDS.len()];
    let market_actions = if state.include_draft_market_action {
        vec![state.market_fields.build_action(obs, kind)]
    } else {
        Vec::new()
    };
    let mut assumptions = CounterpartyAssumptions::default();
    if !obs.cancel_locked {
        assumptions.assumed_cancelled_offer_ids = state.assumed_cancelled_offer_ids.clone();
    }
    if state.assume_cosign_swaps {
        assumptions.assumed_cosigned_swaps = state.staged_bundle.atomic_swaps.clone();
    }
    if state.assume_cosign_dual_escrows {
        assumptions.assumed_cosigned_dual_escrows = state.staged_bundle.dual_escrows.clone();
    }
    if state.assume_peer_deliveries {
        for dual in obs.dual_escrows.values() {
            if dual.buyer == obs.seat {
                assumptions.assumed_peer_deliveries.push((
                    dual.seller,
                    ContractDeliveryOrder {
                        counterparty: dual.buyer,
                        good: dual.good,
                        gross_amount: dual.required_units,
                        domain_id: dual.domain_id,
                        dual_escrow_id: Some(dual.escrow_id),
                    },
                ));
            }
        }
    }
    assumptions.assumed_bounced_check_ids = state.assumed_bounced_check_ids.clone();

    HumanWhatIfRequest {
        seat: obs.seat,
        market_actions,
        cancel_lock_at: None,
        bundle: state.staged_bundle.clone(),
        tie_mode: state.tie_mode,
        assumptions,
    }
}

pub(crate) fn market_field_count(kind: MarketActionKind) -> usize {
    match kind {
        MarketActionKind::PostOffer => 7,
        MarketActionKind::CancelOffer
        | MarketActionKind::CancelCheck
        | MarketActionKind::CancelExpiredEscrow => 1,
        MarketActionKind::CreateCheck => 6,
        MarketActionKind::CreateEscrow => 7,
        MarketActionKind::RecordIntentPledge => 5,
        MarketActionKind::StandForOffice => 5,
        MarketActionKind::FlagWashFreeze => 1,
        MarketActionKind::TownImport => 3,
    }
}

pub(crate) fn bundle_field_count(section: BundleSection) -> usize {
    match section {
        BundleSection::ConverterRuns | BundleSection::ProjectDeliveries => 2,
        BundleSection::AtomicSwaps => 8,
        BundleSection::ContractDeliveries => 5,
        BundleSection::DualEscrows => 9,
        BundleSection::DebtRepayment | BundleSection::CheckCashes => 1,
        BundleSection::EscrowFinishes => 3,
        BundleSection::CouncilVote | BundleSection::CharterBids => 2,
    }
}

fn step_units(val: Units, delta: i8, step: Units, min_val: Units) -> Units {
    if delta >= 0 {
        val.saturating_add(step)
    } else {
        val.saturating_sub(step).max(min_val)
    }
}

fn adjust_opt_u8(val: &mut Option<u8>, delta: i8, upper: u8) {
    let cap = upper.max(1);
    *val = match (*val, delta >= 0) {
        (None, true) => Some(0),
        (Some(d), true) if d + 1 < cap => Some(d + 1),
        (Some(_), true) => None,
        (None, false) => Some(cap - 1),
        (Some(0), false) => None,
        (Some(d), false) => Some(d - 1),
    };
}

fn adjust_market_field(
    fields: &mut MarketComposerFields,
    kind: MarketActionKind,
    field_idx: usize,
    delta: i8,
    seat_count: u8,
    turn: u8,
) {
    let n = seat_count.max(1);
    let step_idx = |curr: u8, modulo: u8| -> u8 {
        let m = modulo.max(1);
        if delta >= 0 {
            (curr + 1) % m
        } else {
            (curr + m - 1) % m
        }
    };

    match kind {
        MarketActionKind::PostOffer => match field_idx {
            0 => fields.side_buy = !fields.side_buy,
            1 => fields.good_kind_raw = !fields.good_kind_raw,
            2 => fields.good_idx = step_idx(fields.good_idx, n),
            3 => fields.amount = step_units(fields.amount, delta, 250, 100),
            4 => {
                fields.price_per_unit_cred =
                    step_units(fields.price_per_unit_cred, delta, 100, 100);
            }
            5 => adjust_opt_u8(&mut fields.domain_id, delta, 4),
            6 => fields.is_hybrid = !fields.is_hybrid,
            _ => {}
        },
        MarketActionKind::CancelOffer
        | MarketActionKind::CancelCheck
        | MarketActionKind::CancelExpiredEscrow => {
            if delta >= 0 {
                fields.target_id = fields.target_id.saturating_add(1);
            } else {
                fields.target_id = fields.target_id.saturating_sub(1).max(1);
            }
        }
        MarketActionKind::CreateCheck => match field_idx {
            0 => fields.counterparty = step_idx(fields.counterparty, n),
            1 => fields.check_asset_mode = step_idx(fields.check_asset_mode, 3),
            2 => fields.good_idx = step_idx(fields.good_idx, n),
            3 => fields.amount = step_units(fields.amount, delta, 250, 100),
            4 => fields.deliver_min = step_units(fields.deliver_min, delta, 250, 100),
            5 => {
                if delta >= 0 {
                    fields.expiration_turn = if fields.expiration_turn == 0 {
                        turn.saturating_add(1).min(HARD_TURN_CAP)
                    } else {
                        fields.expiration_turn.saturating_add(1).min(HARD_TURN_CAP)
                    };
                } else {
                    fields.expiration_turn = fields.expiration_turn.saturating_sub(1);
                }
            }
            _ => {}
        },
        MarketActionKind::CreateEscrow => match field_idx {
            0 => fields.counterparty = step_idx(fields.counterparty, n),
            1 => fields.amount = step_units(fields.amount, delta, 250, 100),
            2 => fields.has_condition = !fields.has_condition,
            3 => fields.has_bond = !fields.has_bond,
            4 => fields.bond_buyer_dvp = !fields.bond_buyer_dvp,
            5 => {
                fields.bond_required_units =
                    step_units(fields.bond_required_units, delta, 250, 100);
            }
            6 => {
                if delta >= 0 {
                    fields.cancel_after_turn = if fields.cancel_after_turn == 0 {
                        turn.saturating_add(1).min(HARD_TURN_CAP)
                    } else {
                        fields
                            .cancel_after_turn
                            .saturating_add(1)
                            .min(HARD_TURN_CAP)
                    };
                } else {
                    fields.cancel_after_turn = fields.cancel_after_turn.saturating_sub(1);
                }
            }
            _ => {}
        },
        MarketActionKind::RecordIntentPledge => match field_idx {
            0 => {
                fields.target_id = if delta >= 0 {
                    fields.target_id.saturating_add(1)
                } else {
                    fields.target_id.saturating_sub(1).max(1)
                }
            }
            1 => fields.counterparty = step_idx(fields.counterparty, n),
            2 => fields.pledge_target_kind = step_idx(fields.pledge_target_kind, 3),
            3 => {
                if delta >= 0 {
                    fields.office_turn =
                        fields.office_turn.saturating_add(4).clamp(4, HARD_TURN_CAP);
                } else {
                    fields.office_turn = fields.office_turn.saturating_sub(4).max(4);
                }
            }
            4 => fields.honor_weight = step_units(fields.honor_weight, delta, 100, 100),
            _ => {}
        },
        MarketActionKind::StandForOffice => match field_idx {
            0 => {
                fields.platform_raw_tariff_bps = adjust_bps(fields.platform_raw_tariff_bps, delta);
            }
            1 => {
                fields.platform_refined_tariff_bps =
                    adjust_bps(fields.platform_refined_tariff_bps, delta);
            }
            2 => adjust_opt_u8(&mut fields.platform_admit_domain, delta, 4),
            3 => adjust_opt_u8(&mut fields.platform_revoke_domain, delta, 4),
            4 => fields.counterparty = step_idx(fields.counterparty, n),
            _ => {}
        },
        MarketActionKind::FlagWashFreeze => {
            fields.counterparty = step_idx(fields.counterparty, n);
        }
        MarketActionKind::TownImport => match field_idx {
            0 => fields.good_kind_raw = !fields.good_kind_raw,
            1 => fields.good_idx = step_idx(fields.good_idx, n),
            2 => fields.amount = step_units(fields.amount, delta, 250, 100),
            _ => {}
        },
    }
}

fn adjust_bps(val: u16, delta: i8) -> u16 {
    if delta >= 0 {
        val.saturating_add(100).min(3_500)
    } else {
        val.saturating_sub(100)
    }
}

#[derive(Clone, Copy)]
struct BundleFieldContext {
    seat_count: u8,
    turn: u8,
    recipe_count: usize,
    project_count: usize,
}

fn adjust_bundle_field(
    fields: &mut BundleComposerFields,
    section: BundleSection,
    field_idx: usize,
    delta: i8,
    ctx: BundleFieldContext,
) {
    let BundleFieldContext {
        seat_count,
        turn,
        recipe_count,
        project_count,
    } = ctx;
    let n = seat_count.max(1);
    let step_idx = |curr: u8, modulo: u8| -> u8 {
        let m = modulo.max(1);
        if delta >= 0 {
            (curr + 1) % m
        } else {
            (curr + m - 1) % m
        }
    };

    match section {
        BundleSection::ConverterRuns => match field_idx {
            0 => {
                let m = recipe_count.max(1);
                fields.recipe_idx = if delta >= 0 {
                    (fields.recipe_idx + 1) % m
                } else {
                    (fields.recipe_idx + m - 1) % m
                };
            }
            1 => {
                fields.runs = if delta >= 0 {
                    fields.runs.saturating_add(1).min(16)
                } else {
                    fields.runs.saturating_sub(1)
                };
            }
            _ => {}
        },
        BundleSection::ProjectDeliveries => match field_idx {
            0 => {
                let m = u16::try_from(project_count.max(1)).unwrap_or(1);
                let zero_based = fields.project_id.saturating_sub(1) % m;
                let next = if delta >= 0 {
                    (zero_based + 1) % m
                } else {
                    (zero_based + m - 1) % m
                };
                fields.project_id = next + 1;
            }
            1 => {
                fields.batches = if delta >= 0 {
                    fields.batches.saturating_add(1).min(16)
                } else {
                    fields.batches.saturating_sub(1)
                };
            }
            _ => {}
        },
        BundleSection::AtomicSwaps => match field_idx {
            0 => {
                fields.swap_id = if delta >= 0 {
                    fields.swap_id.saturating_add(1)
                } else {
                    fields.swap_id.saturating_sub(1).max(1)
                }
            }
            1 => fields.swap_taker = step_idx(fields.swap_taker, n),
            2 => fields.swap_maker_raw = !fields.swap_maker_raw,
            3 => fields.swap_maker_good = step_idx(fields.swap_maker_good, n),
            4 => fields.swap_maker_amount = step_units(fields.swap_maker_amount, delta, 250, 100),
            5 => fields.swap_taker_raw = !fields.swap_taker_raw,
            6 => fields.swap_taker_good = step_idx(fields.swap_taker_good, n),
            7 => fields.swap_taker_amount = step_units(fields.swap_taker_amount, delta, 250, 100),
            _ => {}
        },
        BundleSection::ContractDeliveries => match field_idx {
            0 => fields.cd_counterparty = step_idx(fields.cd_counterparty, n),
            1 => fields.cd_raw = !fields.cd_raw,
            2 => fields.cd_good = step_idx(fields.cd_good, n),
            3 => fields.cd_amount = step_units(fields.cd_amount, delta, 250, 100),
            4 => {
                fields.cd_dual_escrow_id = match (fields.cd_dual_escrow_id, delta >= 0) {
                    (None, true) => Some(1),
                    (Some(v), true) => Some(v.saturating_add(1)),
                    (None, false) => None,
                    (Some(v), false) if v <= 1 => None,
                    (Some(v), false) => Some(v - 1),
                };
            }
            _ => {}
        },
        BundleSection::DualEscrows => match field_idx {
            0 => {
                fields.dual_id = if delta >= 0 {
                    fields.dual_id.saturating_add(1)
                } else {
                    fields.dual_id.saturating_sub(1).max(1)
                }
            }
            1 => fields.dual_seller = step_idx(fields.dual_seller, n),
            2 => fields.dual_raw = !fields.dual_raw,
            3 => fields.dual_good = step_idx(fields.dual_good, n),
            4 => {
                fields.dual_required_units = step_units(fields.dual_required_units, delta, 250, 100)
            }
            5 => fields.dual_payment_cred = step_units(fields.dual_payment_cred, delta, 250, 200),
            6 => {
                fields.dual_buyer_bond_cred =
                    step_units(fields.dual_buyer_bond_cred, delta, 100, 100)
            }
            7 => {
                fields.dual_seller_bond_cred =
                    step_units(fields.dual_seller_bond_cred, delta, 100, 100)
            }
            8 => {
                if delta >= 0 {
                    fields.dual_deadline_turn = if fields.dual_deadline_turn == 0 {
                        turn.saturating_add(1).min(HARD_TURN_CAP)
                    } else {
                        fields
                            .dual_deadline_turn
                            .saturating_add(1)
                            .min(HARD_TURN_CAP)
                    };
                } else {
                    fields.dual_deadline_turn = fields.dual_deadline_turn.saturating_sub(1);
                }
            }
            _ => {}
        },
        BundleSection::DebtRepayment => {
            fields.debt_repayment_cred = step_units(fields.debt_repayment_cred, delta, 250, 0);
        }
        BundleSection::EscrowFinishes => match field_idx {
            0 => {
                fields.escrow_finish_id = if delta >= 0 {
                    fields.escrow_finish_id.saturating_add(1)
                } else {
                    fields.escrow_finish_id.saturating_sub(1).max(1)
                }
            }
            1 => fields.escrow_use_preimage = !fields.escrow_use_preimage,
            2 => {
                fields.escrow_preimage_byte = if delta >= 0 {
                    fields.escrow_preimage_byte.wrapping_add(1).max(1)
                } else {
                    fields.escrow_preimage_byte.saturating_sub(1).max(1)
                };
            }
            _ => {}
        },
        BundleSection::CheckCashes => {
            fields.check_cash_id = if delta >= 0 {
                fields.check_cash_id.saturating_add(1)
            } else {
                fields.check_cash_id.saturating_sub(1).max(1)
            };
        }
        BundleSection::CouncilVote => match field_idx {
            0 => fields.vote_tm = step_idx(fields.vote_tm, n),
            1 => fields.vote_cc = step_idx(fields.vote_cc, n),
            _ => {}
        },
        BundleSection::CharterBids => match field_idx {
            0 => fields.charter_role_idx = step_idx(fields.charter_role_idx, 3),
            1 => fields.charter_bid_cred = step_units(fields.charter_bid_cred, delta, 100, 0),
            _ => {}
        },
    }
}

fn apply_composer_draft_overrides(obs: &SeatObservation, state: &mut SeatUiState) {
    let n = obs.spec.seat_count.max(1);
    for token in state.composer_draft.split_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "amt" => {
                if let Ok(parsed) = v.parse::<Units>() {
                    state.market_fields.amount = parsed.max(1);
                    state.bundle_fields.cd_amount = parsed.max(1);
                    state.bundle_fields.dual_required_units = parsed.max(1);
                }
            }
            "px" => {
                if let Ok(parsed) = v.parse::<Units>() {
                    state.market_fields.price_per_unit_cred = parsed.max(1);
                    state.bundle_fields.dual_payment_cred = parsed.max(2);
                }
            }
            "id" => {
                if let Ok(parsed) = v.parse::<u64>() {
                    state.market_fields.target_id = parsed.max(1);
                    state.bundle_fields.check_cash_id = parsed.max(1);
                    state.bundle_fields.escrow_finish_id = parsed.max(1);
                    state.bundle_fields.swap_id = parsed.max(1);
                    state.bundle_fields.dual_id = parsed.max(1);
                }
            }
            "peer" => {
                if let Ok(parsed) = v.parse::<u8>() {
                    state.market_fields.counterparty = parsed % n;
                    state.bundle_fields.cd_counterparty = parsed % n;
                    state.bundle_fields.swap_taker = parsed % n;
                    state.bundle_fields.dual_seller = parsed % n;
                }
            }
            "runs" => {
                if let Ok(parsed) = v.parse::<u32>() {
                    state.bundle_fields.runs = parsed;
                }
            }
            "batches" => {
                if let Ok(parsed) = v.parse::<u32>() {
                    state.bundle_fields.batches = parsed;
                }
            }
            "debt" => {
                if let Ok(parsed) = v.parse::<Units>() {
                    state.bundle_fields.debt_repayment_cred = parsed.max(0);
                }
            }
            "bid" => {
                if let Ok(parsed) = v.parse::<Units>() {
                    state.bundle_fields.charter_bid_cred = parsed.max(0);
                }
            }
            _ => {}
        }
    }
}

fn clamp_bundle_section_idx(obs: &SeatObservation, state: &mut SeatUiState) {
    let len = visible_bundle_sections(obs.turn).len();
    if len > 0 {
        state.selection.bundle_section_idx %= len;
    } else {
        state.selection.bundle_section_idx = 0;
    }
}

fn clamp_chronicle_idx(obs: &SeatObservation, state: &mut SeatUiState) {
    if obs.public_receipts.is_empty() {
        state.chronicle_receipt_idx = 0;
    } else {
        state.chronicle_receipt_idx = obs.public_receipts.len() - 1;
    }
    state.chronicle_scroll = 0;
}

pub(crate) fn preview_selected_asset(fields: &MarketComposerFields, seat_count: u8) -> AssetId {
    fields.selected_good(seat_count)
}

pub(crate) fn apply_lobby_key(
    state: &mut crate::state::LobbyState,
    overrides: league_seat_types::LobbyCliOverrides,
    key: SeatKeyEvent,
) -> crate::state::LobbyAction {
    use crate::state::LobbyAction;

    if !key.is_repeat {
        if matches!(key.code, SeatKeyCode::Char('q') | SeatKeyCode::Esc)
            || (key.code == SeatKeyCode::Char('c') && key.modifiers.ctrl)
        {
            return LobbyAction::Quit;
        }
        if key.code == SeatKeyCode::Enter {
            return LobbyAction::StartSeason;
        }
    }

    let total_rows = state.total_rows();
    let seed_row = state.seed_row_idx();
    let clock_row = state.clock_row_idx();
    let pins_row = state.pins_row_idx();

    match key.code {
        SeatKeyCode::Up | SeatKeyCode::BackTab => {
            if state.focus_row == 0 {
                state.focus_row = total_rows.saturating_sub(1);
            } else {
                state.focus_row -= 1;
            }
        }
        SeatKeyCode::Down | SeatKeyCode::Tab => {
            state.focus_row = (state.focus_row + 1) % total_rows.max(1);
        }
        SeatKeyCode::Char(ch) if state.focus_row == seed_row && ch.is_ascii_digit() => {
            if !key.modifiers.ctrl && state.seed_text.len() < 20 {
                if state.seed_text == "0" {
                    state.seed_text.clear();
                }
                state.seed_text.push(ch);
            }
        }
        SeatKeyCode::Backspace if state.focus_row == seed_row => {
            state.seed_text.pop();
        }
        SeatKeyCode::Left | SeatKeyCode::Char('-') => {
            if state.focus_row == 0 {
                state.set_seat_count_step(false);
            } else if (1..=usize::from(state.seat_count)).contains(&state.focus_row) {
                state.toggle_seat_role(league_seat_types::Seat((state.focus_row - 1) as u8));
            } else if state.focus_row == seed_row {
                if let Ok(cur) = state.seed_text.parse::<u64>() {
                    state.seed_text = alloc::format!("{}", cur.saturating_sub(1));
                }
            } else if state.focus_row == clock_row {
                if !overrides.untimed && overrides.turn_clock_secs.is_none() {
                    if state.untimed {
                        state.untimed = false;
                        state.turn_clock_secs = 210;
                    } else {
                        state.turn_clock_secs = state.turn_clock_secs.saturating_sub(15).max(180);
                    }
                }
            } else if state.focus_row == pins_row && !overrides.pins_enabled {
                state.pins_enabled = !state.pins_enabled;
            }
        }
        SeatKeyCode::Right | SeatKeyCode::Char('+') | SeatKeyCode::Char(' ') => {
            if state.focus_row == 0 {
                state.set_seat_count_step(true);
            } else if (1..=usize::from(state.seat_count)).contains(&state.focus_row) {
                state.toggle_seat_role(league_seat_types::Seat((state.focus_row - 1) as u8));
            } else if state.focus_row == seed_row {
                if let Ok(cur) = state.seed_text.parse::<u64>() {
                    let next = cur.saturating_add(1);
                    state.seed_text = alloc::format!("{next}");
                } else {
                    state.seed_text = alloc::borrow::ToOwned::to_owned("1");
                }
            } else if state.focus_row == clock_row {
                if !overrides.untimed && overrides.turn_clock_secs.is_none() {
                    if key.code == SeatKeyCode::Char(' ') {
                        state.untimed = !state.untimed;
                    } else if state.untimed {
                        state.untimed = false;
                        state.turn_clock_secs = 180;
                    } else {
                        state.turn_clock_secs = (state.turn_clock_secs + 15).min(300);
                    }
                }
            } else if state.focus_row == pins_row && !overrides.pins_enabled {
                state.pins_enabled = !state.pins_enabled;
            }
        }
        _ => {}
    }

    LobbyAction::None
}

pub(crate) fn apply_awaiting_reveal_key(key: SeatKeyEvent) -> Option<SeatIntent> {
    if key.is_repeat {
        return None;
    }
    if matches!(key.code, SeatKeyCode::Char('q') | SeatKeyCode::Esc)
        || (key.code == SeatKeyCode::Char('c') && key.modifiers.ctrl)
    {
        return Some(SeatIntent::quit());
    }
    if matches!(key.code, SeatKeyCode::Enter | SeatKeyCode::Char(' ')) {
        return Some(SeatIntent::submit_mandate_reveal());
    }
    None
}

pub(crate) fn apply_end_of_season_key(
    data: &league_seat_types::EndOfSeasonData,
    state: &mut crate::state::EndOfSeasonUiState,
    key: SeatKeyEvent,
) -> Option<SeatIntent> {
    use crate::state::EndOfSeasonTab;

    if !key.is_repeat {
        if matches!(key.code, SeatKeyCode::Char('q') | SeatKeyCode::Esc)
            || (key.code == SeatKeyCode::Char('c') && key.modifiers.ctrl)
        {
            return Some(SeatIntent::quit());
        }
        if key.code == SeatKeyCode::Char('e')
            || (key.code == SeatKeyCode::Enter && state.active_tab == EndOfSeasonTab::ReplayExport)
        {
            return Some(SeatIntent::export_replay());
        }
        if key.code == SeatKeyCode::Char('t') && state.active_tab == EndOfSeasonTab::ReplayExport {
            return Some(SeatIntent::export_transcript());
        }
        if key.code == SeatKeyCode::Char('c') {
            state.plain_codes = !state.plain_codes;
            return None;
        }
    }

    let max_scroll = end_of_season_total_rows(data, state).saturating_sub(1);
    match key.code {
        SeatKeyCode::Char('1') => {
            state.active_tab = EndOfSeasonTab::Scoreboard;
            state.scroll = 0;
        }
        SeatKeyCode::Char('2') => {
            state.active_tab = EndOfSeasonTab::Mandates;
            state.scroll = 0;
        }
        SeatKeyCode::Char('3') => {
            state.active_tab = EndOfSeasonTab::SeasonMetrics;
            state.scroll = 0;
        }
        SeatKeyCode::Char('4') => {
            state.active_tab = EndOfSeasonTab::ReplayExport;
            state.scroll = 0;
        }
        SeatKeyCode::Tab | SeatKeyCode::Right => {
            state.active_tab = state.active_tab.next();
            state.scroll = 0;
        }
        SeatKeyCode::BackTab | SeatKeyCode::Left => {
            state.active_tab = state.active_tab.prev();
            state.scroll = 0;
        }
        SeatKeyCode::Up => {
            state.scroll = state.scroll.saturating_sub(1);
        }
        SeatKeyCode::Down => {
            scroll_down_clamped(&mut state.scroll, 1, max_scroll);
        }
        SeatKeyCode::PageUp => {
            state.scroll = state.scroll.saturating_sub(8);
        }
        SeatKeyCode::PageDown => {
            scroll_down_clamped(&mut state.scroll, 8, max_scroll);
        }
        SeatKeyCode::Home => {
            state.scroll = 0;
        }
        _ => {}
    }
    None
}
