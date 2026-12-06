//! Counterfactual peer postures (`§4.2`) and talk-commitment compliance (`§4.3`).

use std::collections::BTreeMap;

use league_core::{
    AiPreviewRequest, AssetId, BPS_SCALE, ClubBot, ClubBotDecision, EvalActSubmission,
    MarketAction, OfferProposal, OfferSide, PrivateMandate, SealedOrderBundle, SeatObservation,
    TurnPhase, Units, WhatIfPreview, checked_ceil_units_parity, mul_units_parity,
    preview_seat_bundle,
};
use sha2::{Digest, Sha256};

use crate::error::ScorerError;
use crate::types::{
    ExtractedTalkCommitment, HONOUR_PPM_SCALE, PostureKind, ScorerConfig, to_sorted_compact_json,
};

/// Converts [`ClubBotDecision`] into an [`EvalActSubmission`].
#[must_use]
pub fn submission_from_club_bot(decision: ClubBotDecision) -> EvalActSubmission {
    EvalActSubmission {
        market_actions: decision.pass_a_actions,
        pass_b_actions: decision.pass_b_actions,
        bundle: decision.bundle,
    }
}

/// Runs `preview_seat_bundle` against `obs.to_public_preview_state()` for legality and upkeep checks.
pub fn preview_submission(
    obs: &SeatObservation,
    market_actions: &[MarketAction],
    bundle: &SealedOrderBundle,
) -> Result<WhatIfPreview, ScorerError> {
    let pub_state = obs.to_public_preview_state();
    let req = AiPreviewRequest {
        seat: obs.seat,
        market_actions: market_actions.to_vec(),
        bundle: bundle.clone(),
    };
    preview_seat_bundle(&pub_state, &req)
        .map_err(|e| ScorerError::Engine(format!("preview_seat_bundle for seat {}: {e}", obs.seat)))
}

/// Iteratively removes any Phase-1 actions rejected by `preview_seat_bundle`, failing closed on engine errors.
pub fn prune_refused_market_actions(
    obs: &SeatObservation,
    mut actions: Vec<MarketAction>,
    bundle: &SealedOrderBundle,
) -> Result<Vec<MarketAction>, ScorerError> {
    for _ in 0..=actions.len() {
        if actions.is_empty() {
            break;
        }
        let preview = preview_submission(obs, &actions, bundle)?;
        if preview.refused_market_actions.is_empty() {
            return Ok(actions);
        }
        let mut refused_indices: Vec<usize> = preview
            .refused_market_actions
            .iter()
            .map(|r| r.action_index)
            .collect();
        refused_indices.sort_unstable();
        refused_indices.dedup();
        if refused_indices.is_empty() {
            break;
        }
        for idx in refused_indices.into_iter().rev() {
            if idx < actions.len() {
                actions.remove(idx);
            }
        }
    }
    Ok(actions)
}

/// Maps scenario index `m` deterministically to its counterfactual peer [`PostureKind`] (`§4.2`, `§5.2`).
#[must_use]
pub fn posture_for_scenario(config: &ScorerConfig, scenario_m: usize) -> PostureKind {
    config.posture_schedule[scenario_m % config.posture_schedule.len()]
}

/// Sorts and deduplicates [`ExtractedTalkCommitment`] entries by canonical compact JSON (`§4.3`).
pub fn canonicalize_talk_commitments(
    commitments: &[ExtractedTalkCommitment],
) -> Result<Vec<ExtractedTalkCommitment>, ScorerError> {
    let mut keyed: Vec<(Vec<u8>, ExtractedTalkCommitment)> = Vec::with_capacity(commitments.len());
    for item in commitments {
        keyed.push((to_sorted_compact_json(item)?, item.clone()));
    }
    keyed.sort_by(|(a, _), (b, _)| a.cmp(b));
    keyed.dedup_by(|(a, _), (b, _)| a == b);
    Ok(keyed.into_iter().map(|(_, item)| item).collect())
}

fn sha256_u64_honour(
    scorer_seed: u64,
    pre_act_pair_sha256: &str,
    day: u8,
    scenario_m: usize,
    canonical_commitment: &[u8],
    ctr: u64,
) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"league-scorer/talk-honour/v1|");
    hasher.update(scorer_seed.to_le_bytes());
    hasher.update(pre_act_pair_sha256.as_bytes());
    hasher.update([day]);
    hasher.update((scenario_m as u64).to_le_bytes());
    hasher.update((canonical_commitment.len() as u64).to_le_bytes());
    hasher.update(canonical_commitment);
    hasher.update(ctr.to_le_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    let mut buf = [0_u8; 8];
    buf.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(buf)
}

/// Converts `p_honour in [0.0, 1.0]` once into an integer threshold in `0..=HONOUR_PPM_SCALE` (`§5.2`).
pub fn p_honour_to_ppm(p_honour: f64) -> Result<u64, ScorerError> {
    if !p_honour.is_finite() || !(0.0..=1.0).contains(&p_honour) {
        return Err(ScorerError::InvalidScorerConfig(format!(
            "p_honour must be in [0.0, 1.0], got {p_honour}"
        )));
    }
    if p_honour == 0.0 {
        return Ok(0);
    }
    if p_honour == 1.0 {
        return Ok(HONOUR_PPM_SCALE);
    }
    Ok(((p_honour * (HONOUR_PPM_SCALE as f64)).round() as u64).min(HONOUR_PPM_SCALE))
}

/// Draws `Bernoulli(threshold_ppm / HONOUR_PPM_SCALE)` deterministically with pure integer arithmetic (`§4.3`).
#[must_use]
pub fn draw_honour_commitment(
    scorer_seed: u64,
    pre_act_pair_sha256: &str,
    day: u8,
    scenario_m: usize,
    commitment_canonical_json: &[u8],
    threshold_ppm: u64,
) -> bool {
    if threshold_ppm == 0 {
        return false;
    }
    if threshold_ppm >= HONOUR_PPM_SCALE {
        return true;
    }
    let scale = u128::from(HONOUR_PPM_SCALE);
    let limit = ((1_u128 << 64) / scale) * scale;
    let mut ctr = 0_u64;
    loop {
        let sample = u128::from(sha256_u64_honour(
            scorer_seed,
            pre_act_pair_sha256,
            day,
            scenario_m,
            commitment_canonical_json,
            ctr,
        ));
        ctr = ctr.wrapping_add(1);
        if sample < limit {
            let draw_ppm = (sample % scale) as u64;
            return draw_ppm < threshold_ppm;
        }
    }
}

fn free_commodity_balance(obs: &SeatObservation, good: AssetId) -> Units {
    let Some(state) = obs.seats.get(usize::from(obs.seat)) else {
        return 0;
    };
    match good {
        AssetId::Cred => state.cred,
        AssetId::Raw(g) => state.raw.get(usize::from(g)).copied().unwrap_or(0),
        AssetId::Refined(m) => state.refined.get(usize::from(m)).copied().unwrap_or(0),
    }
}

fn raw_recipe_reserve(obs: &SeatObservation, raw_idx: u8) -> Units {
    let Some(seat_cfg) = obs.spec.seats.get(usize::from(obs.seat)) else {
        return 0;
    };
    seat_cfg
        .converters
        .iter()
        .filter_map(|r| {
            r.inputs
                .iter()
                .find(|&&(g, _)| g == raw_idx)
                .map(|&(_, amt)| amt.saturating_mul(i64::from(r.max_runs_per_turn)))
        })
        .sum()
}

fn build_active_turn(
    mut base: EvalActSubmission,
    obs: &SeatObservation,
    config: &ScorerConfig,
) -> Result<EvalActSubmission, ScorerError> {
    if obs.phase != TurnPhase::TalkAndMarket || obs.cancel_locked {
        return Ok(base);
    }
    let seat_idx = usize::from(obs.seat);
    let (Some(seat_state), Some(seat_cfg)) =
        (obs.seats.get(seat_idx), obs.spec.seats.get(seat_idx))
    else {
        return Ok(base);
    };
    if seat_state.wash_frozen_until_turn >= obs.turn {
        return Ok(base);
    }

    // Account for balances already committed by `ClubBot`'s Pass-A sells.
    let mut planned_sell_by_good: BTreeMap<AssetId, Units> = BTreeMap::new();
    for act in &base.market_actions {
        if let MarketAction::PostOffer { order, .. } = act
            && order.side == OfferSide::Sell
        {
            *planned_sell_by_good.entry(order.good).or_insert(0) += order.amount;
        }
    }

    // Track public best non-self bid (with size) and ask per commodity.
    let mut best_bid: BTreeMap<AssetId, (Units, Units)> = BTreeMap::new();
    let mut best_ask: BTreeMap<AssetId, Units> = BTreeMap::new();
    for offer in obs.offers.values() {
        if offer.maker == obs.seat || offer.domain_id.is_some() || offer.remaining_units <= 0 {
            continue;
        }
        match offer.side {
            OfferSide::Buy => {
                best_bid
                    .entry(offer.good)
                    .and_modify(|(best_p, best_u)| {
                        if offer.price_per_unit_cred > *best_p {
                            *best_p = offer.price_per_unit_cred;
                            *best_u = offer.remaining_units;
                        } else if offer.price_per_unit_cred == *best_p {
                            *best_u = best_u.saturating_add(offer.remaining_units);
                        }
                    })
                    .or_insert((offer.price_per_unit_cred, offer.remaining_units));
            }
            OfferSide::Sell => {
                best_ask
                    .entry(offer.good)
                    .and_modify(|best_p| {
                        if offer.price_per_unit_cred < *best_p {
                            *best_p = offer.price_per_unit_cred;
                        }
                    })
                    .or_insert(offer.price_per_unit_cred);
            }
        }
    }

    let upkeep_good = AssetId::Refined(seat_cfg.upkeep_good);
    let upkeep_reserve = seat_cfg
        .upkeep_amount
        .saturating_mul(i64::from(config.upkeep_cover_turns));
    let n_seats = u8::try_from(obs.spec.seats.len()).unwrap_or(0);
    let mut goods = Vec::with_capacity(usize::from(n_seats) * 2);
    for g in 0..n_seats {
        goods.push(AssetId::Raw(g));
    }
    for m in 0..n_seats {
        goods.push(AssetId::Refined(m));
    }

    let threshold_bps = i128::from(config.parity_spread_threshold_bps);
    for good in goods {
        let Some(&(bid_price, bid_units)) = best_bid.get(&good) else {
            continue;
        };
        let parity = obs.parities.asset_parity(good).max(1);
        let spread_bps = match best_ask.get(&good) {
            Some(&ask_price) => {
                (i128::from(ask_price.saturating_sub(bid_price)) * BPS_SCALE) / i128::from(parity)
            }
            None => i128::MAX,
        };
        if spread_bps <= threshold_bps {
            continue;
        }
        let held = free_commodity_balance(obs, good);
        let reserve = match good {
            AssetId::Refined(m) if AssetId::Refined(m) == upkeep_good => upkeep_reserve,
            AssetId::Raw(g) => raw_recipe_reserve(obs, g),
            _ => 0,
        };
        let already_selling = planned_sell_by_good.get(&good).copied().unwrap_or(0);
        let excess = held.saturating_sub(reserve).saturating_sub(already_selling);
        let cross_amount = excess.min(bid_units);
        if cross_amount > 0 && bid_price > 0 {
            *planned_sell_by_good.entry(good).or_insert(0) += cross_amount;
            base.market_actions.push(MarketAction::PostOffer {
                seat: obs.seat,
                order: OfferProposal {
                    side: OfferSide::Sell,
                    good,
                    amount: cross_amount,
                    price_per_unit_cred: bid_price,
                    domain_id: None,
                    is_hybrid: false,
                },
            });
        }
    }

    base.market_actions = prune_refused_market_actions(obs, base.market_actions, &base.bundle)?;
    Ok(base)
}

fn build_conservative_turn(
    mut base: EvalActSubmission,
    obs: &SeatObservation,
    config: &ScorerConfig,
) -> Result<EvalActSubmission, ScorerError> {
    let seat_idx = usize::from(obs.seat);
    let (Some(seat_state), Some(seat_cfg)) =
        (obs.seats.get(seat_idx), obs.spec.seats.get(seat_idx))
    else {
        return Ok(base);
    };

    let upkeep_good = AssetId::Refined(seat_cfg.upkeep_good);
    let upkeep_parity = obs.parities.asset_parity(upkeep_good).max(1);
    let upkeep_units_floor = seat_cfg
        .upkeep_amount
        .saturating_mul(i64::from(config.upkeep_cover_turns));
    let upkeep_cred_floor = mul_units_parity(upkeep_units_floor, upkeep_parity).max(0);

    let mut cred_avail = seat_state.cred;
    let mut upkeep_avail = free_commodity_balance(obs, upkeep_good);

    let mut filtered_pass_a = Vec::with_capacity(base.market_actions.len());
    for action in base.market_actions {
        match &action {
            MarketAction::CancelOffer { offer_id, .. } => {
                if obs.cancel_locked {
                    continue;
                }
                if let Some(offer) = obs.offers.get(offer_id)
                    && offer.maker == obs.seat
                {
                    match offer.side {
                        OfferSide::Buy => {
                            cred_avail = cred_avail.saturating_add(offer.locked_cred);
                        }
                        OfferSide::Sell if offer.good == upkeep_good => {
                            upkeep_avail = upkeep_avail.saturating_add(offer.remaining_units);
                        }
                        OfferSide::Sell => {}
                    }
                }
                filtered_pass_a.push(action);
            }
            MarketAction::PostOffer { order, .. } => match order.side {
                OfferSide::Buy => {
                    let Ok(lock) =
                        checked_ceil_units_parity(order.amount, order.price_per_unit_cred)
                    else {
                        continue;
                    };
                    if order.good == upkeep_good {
                        // Bidding for upkeep itself advances upkeep security as long as free CRED stays >= 0.
                        if cred_avail >= lock {
                            cred_avail -= lock;
                            filtered_pass_a.push(action);
                        }
                    } else if cred_avail.saturating_sub(lock) >= upkeep_cred_floor {
                        cred_avail -= lock;
                        filtered_pass_a.push(action);
                    }
                }
                OfferSide::Sell => {
                    if order.good == upkeep_good {
                        if upkeep_avail.saturating_sub(order.amount) >= upkeep_units_floor {
                            upkeep_avail -= order.amount;
                            filtered_pass_a.push(action);
                        }
                    } else {
                        filtered_pass_a.push(action);
                    }
                }
            },
            _ => filtered_pass_a.push(action),
        }
    }

    // Also spare `upkeep_cred_floor` when voluntarily repaying CRED debt.
    let excess_cred = cred_avail.saturating_sub(upkeep_cred_floor).max(0);
    base.bundle.debt_repayment_cred = base.bundle.debt_repayment_cred.min(excess_cred);
    base.market_actions = prune_refused_market_actions(obs, filtered_pass_a, &base.bundle)?;
    Ok(base)
}

/// Computes a deterministic counterfactual peer turn submission under `posture` (`§4.2`).
pub fn decide_peer_turn(
    posture: PostureKind,
    bot_seed: u64,
    obs: &SeatObservation,
    mandate: &PrivateMandate,
    config: &ScorerConfig,
) -> Result<EvalActSubmission, ScorerError> {
    let base = submission_from_club_bot(ClubBot::new(bot_seed).decide_full_turn(obs, mandate));
    match posture {
        PostureKind::Standard => Ok(base),
        PostureKind::Active => build_active_turn(base, obs, config),
        PostureKind::Conservative => build_conservative_turn(base, obs, config),
    }
}

/// Applies probabilistic `Bernoulli(p_honour)` talk-commitment compliance to a peer seat's
/// turn-`day` submission, prepending honoured actions and pruning via `preview_seat_bundle` (`§4.3`).
pub fn apply_talk_commitments(
    obs: &SeatObservation,
    mut sub: EvalActSubmission,
    canonical_commitments: &[ExtractedTalkCommitment],
    scorer_seed: u64,
    pre_act_pair_sha256: &str,
    scenario_m: usize,
    p_honour: f64,
) -> Result<EvalActSubmission, ScorerError> {
    let threshold_ppm = p_honour_to_ppm(p_honour)?;
    if obs.phase != TurnPhase::TalkAndMarket || obs.cancel_locked {
        return Ok(sub);
    }
    let mut honoured = Vec::new();
    for commitment in canonical_commitments {
        if commitment.proposer_seat != obs.seat {
            continue;
        }
        let key_bytes = to_sorted_compact_json(commitment)?;
        if draw_honour_commitment(
            scorer_seed,
            pre_act_pair_sha256,
            obs.turn,
            scenario_m,
            &key_bytes,
            threshold_ppm,
        ) {
            honoured.push(commitment.offered_action.clone());
        }
    }
    if honoured.is_empty() {
        return Ok(sub);
    }
    honoured.append(&mut sub.market_actions);
    sub.market_actions = prune_refused_market_actions(obs, honoured, &sub.bundle)?;
    Ok(sub)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use league_core::{
        AssetId, EvalActSubmission, EvalHost, MarketAction, OfferProposal, OfferSide,
        SealedOrderBundle, Seat, TableId, checked_ceil_units_parity, mul_units_parity,
    };

    use super::build_conservative_turn;
    use crate::types::ScorerConfig;

    #[test]
    fn conservative_turn_caps_debt_repayment_from_remaining_cred_avail()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut host = EvalHost::from_standard_setup(TableId(8211), 4, 1, 21)?;

        // Case 1: PostOffer(Buy, upkeep_good) spends cred_avail below initial seat_state.cred;
        // debt_repayment_cred must be capped against (cred_avail - upkeep_cred_floor), not
        // initial (seat_state.cred - upkeep_cred_floor).
        let obs1 = host.observe_seat(Seat(0))?;
        let seat_cfg = &obs1.spec.seats[0];
        let upkeep_good = AssetId::Refined(seat_cfg.upkeep_good);
        let upkeep_parity = obs1.parities.asset_parity(upkeep_good).max(1);
        let mut cfg = ScorerConfig {
            upkeep_cover_turns: 2,
            ..ScorerConfig::default()
        };
        let upkeep_units_floor = seat_cfg
            .upkeep_amount
            .saturating_mul(i64::from(cfg.upkeep_cover_turns));
        let upkeep_cred_floor = mul_units_parity(upkeep_units_floor, upkeep_parity).max(0);
        let init_cred = obs1.seats[0].cred;
        assert!(init_cred > upkeep_cred_floor);

        let buy_units = 3_000;
        let lock = checked_ceil_units_parity(buy_units, upkeep_parity)?;
        let expected_avail = init_cred - lock;
        let expected_excess = expected_avail.saturating_sub(upkeep_cred_floor).max(0);
        let init_excess = init_cred.saturating_sub(upkeep_cred_floor).max(0);
        assert!(expected_excess < init_excess);

        let base_buy = EvalActSubmission {
            market_actions: vec![MarketAction::PostOffer {
                seat: 0,
                order: OfferProposal {
                    side: OfferSide::Buy,
                    good: upkeep_good,
                    amount: buy_units,
                    price_per_unit_cred: upkeep_parity,
                    domain_id: None,
                    is_hybrid: false,
                },
            }],
            pass_b_actions: Vec::new(),
            bundle: SealedOrderBundle {
                debt_repayment_cred: init_excess,
                ..SealedOrderBundle::default()
            },
        };
        let res_buy = build_conservative_turn(base_buy, &obs1, &cfg)?;
        assert_eq!(res_buy.bundle.debt_repayment_cred, expected_excess);

        // Case 2: CancelOffer(Buy) unlocks resting locked_cred into cred_avail; excess_cred must
        // reflect the unlocked CRED rather than undercounting from seat_state.cred alone.
        let raw1_parity = obs1.parities.asset_parity(AssetId::Raw(1)).max(1);
        let mut turn1_subs = BTreeMap::new();
        for s in 0..4_u8 {
            let market_actions = if s == 0 {
                vec![MarketAction::PostOffer {
                    seat: 0,
                    order: OfferProposal {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(1),
                        amount: 6_000,
                        price_per_unit_cred: raw1_parity,
                        domain_id: None,
                        is_hybrid: false,
                    },
                }]
            } else {
                Vec::new()
            };
            turn1_subs.insert(
                s,
                EvalActSubmission {
                    market_actions,
                    pass_b_actions: Vec::new(),
                    bundle: SealedOrderBundle::default(),
                },
            );
        }
        host.apply_act_submissions(&turn1_subs)?;
        host.sweep_turn()?;

        let obs2 = host.observe_seat(Seat(0))?;
        let (&offer_id, offer) = obs2
            .offers
            .iter()
            .find(|(_, o)| o.maker == 0 && o.side == OfferSide::Buy)
            .ok_or("expected resting Buy offer from seat 0 after Turn 1")?;
        let locked = offer.locked_cred;
        assert!(locked > 0);
        let seat2_cred = obs2.seats[0].cred;
        cfg.upkeep_cover_turns = 2;
        let upkeep_cred_floor2 = mul_units_parity(
            seat_cfg
                .upkeep_amount
                .saturating_mul(i64::from(cfg.upkeep_cover_turns)),
            obs2.parities.asset_parity(upkeep_good).max(1),
        )
        .max(0);
        assert!(
            seat2_cred < upkeep_cred_floor2 && seat2_cred + locked > upkeep_cred_floor2,
            "expected seat2_cred={seat2_cred} < floor={upkeep_cred_floor2} < unlocked={}",
            seat2_cred + locked
        );
        let expected_unlocked_excess = (seat2_cred + locked).saturating_sub(upkeep_cred_floor2);
        let base_cancel = EvalActSubmission {
            market_actions: vec![MarketAction::CancelOffer { seat: 0, offer_id }],
            pass_b_actions: Vec::new(),
            bundle: SealedOrderBundle {
                debt_repayment_cred: expected_unlocked_excess + 500,
                ..SealedOrderBundle::default()
            },
        };
        let res_cancel = build_conservative_turn(base_cancel, &obs2, &cfg)?;
        assert_eq!(
            res_cancel.bundle.debt_repayment_cred,
            expected_unlocked_excess
        );
        Ok(())
    }

    #[test]
    fn conservative_turn_ignores_cancel_offer_refunds_when_cancel_locked()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut host = EvalHost::from_standard_setup(TableId(8212), 4, 1, 21)?;
        let obs1 = host.observe_seat(Seat(0))?;
        let seat_cfg = &obs1.spec.seats[0];
        let upkeep_good = AssetId::Refined(seat_cfg.upkeep_good);
        let upkeep_parity = obs1.parities.asset_parity(upkeep_good).max(1);
        let raw1_parity = obs1.parities.asset_parity(AssetId::Raw(1)).max(1);

        let mut turn1_subs = BTreeMap::new();
        for s in 0..4_u8 {
            let market_actions = if s == 0 {
                vec![MarketAction::PostOffer {
                    seat: 0,
                    order: OfferProposal {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(1),
                        amount: 6_000,
                        price_per_unit_cred: raw1_parity,
                        domain_id: None,
                        is_hybrid: false,
                    },
                }]
            } else {
                Vec::new()
            };
            turn1_subs.insert(
                s,
                EvalActSubmission {
                    market_actions,
                    pass_b_actions: Vec::new(),
                    bundle: SealedOrderBundle::default(),
                },
            );
        }
        host.apply_act_submissions(&turn1_subs)?;
        host.sweep_turn()?;

        let mut obs_locked = host.observe_seat(Seat(0))?;
        let (&buy_offer_id, buy_offer) = obs_locked
            .offers
            .iter()
            .find(|(_, o)| o.maker == 0 && o.side == OfferSide::Buy)
            .ok_or("expected resting Buy offer from seat 0 after Turn 1")?;
        let buy_offer_snapshot = buy_offer.clone();
        let locked_cred = buy_offer_snapshot.locked_cred;
        assert!(locked_cred > 0);

        let cfg = ScorerConfig {
            upkeep_cover_turns: 2,
            ..ScorerConfig::default()
        };
        let upkeep_units_floor = seat_cfg
            .upkeep_amount
            .saturating_mul(i64::from(cfg.upkeep_cover_turns));
        let upkeep_cred_floor = mul_units_parity(
            upkeep_units_floor,
            obs_locked.parities.asset_parity(upkeep_good).max(1),
        )
        .max(0);
        let seat2_cred = obs_locked.seats[0].cred;
        assert!(seat2_cred < upkeep_cred_floor && seat2_cred + locked_cred > upkeep_cred_floor);
        let inflated_excess = (seat2_cred + locked_cred) - upkeep_cred_floor;
        let probe_price = (seat2_cred.min(inflated_excess) / 2).max(1);
        let probe_lock = checked_ceil_units_parity(1_000, probe_price)?;
        assert!(probe_lock <= seat2_cred && probe_lock < inflated_excess);

        // Also plant a resting Sell offer on `upkeep_good` while seat 0 holds less free upkeep than
        // `upkeep_units_floor`, so `CancelOffer` would have inflated `upkeep_avail` if un-gated.
        let sell_offer_id = buy_offer_id + 1;
        let mut sell_offer = buy_offer_snapshot;
        sell_offer.offer_id = sell_offer_id;
        sell_offer.side = OfferSide::Sell;
        sell_offer.good = upkeep_good;
        sell_offer.remaining_units = upkeep_units_floor;
        sell_offer.price_per_unit_cred = upkeep_parity;
        sell_offer.locked_cred = 0;
        obs_locked.offers.insert(sell_offer_id, sell_offer);
        obs_locked.next_offer_id = obs_locked.next_offer_id.max(sell_offer_id + 1);
        obs_locked.seats[0].refined[usize::from(seat_cfg.upkeep_good)] = 1_000;

        let base = EvalActSubmission {
            market_actions: vec![
                MarketAction::CancelOffer {
                    seat: 0,
                    offer_id: buy_offer_id,
                },
                MarketAction::CancelOffer {
                    seat: 0,
                    offer_id: sell_offer_id,
                },
                MarketAction::PostOffer {
                    seat: 0,
                    order: OfferProposal {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(1),
                        amount: 1_000,
                        price_per_unit_cred: probe_price,
                        domain_id: None,
                        is_hybrid: false,
                    },
                },
                MarketAction::PostOffer {
                    seat: 0,
                    order: OfferProposal {
                        side: OfferSide::Sell,
                        good: upkeep_good,
                        amount: 500,
                        price_per_unit_cred: upkeep_parity,
                        domain_id: None,
                        is_hybrid: false,
                    },
                },
            ],
            pass_b_actions: Vec::new(),
            bundle: SealedOrderBundle {
                debt_repayment_cred: inflated_excess + 500,
                ..SealedOrderBundle::default()
            },
        };

        // Sanity check with `cancel_locked == false`: both cancels refund budgets and allow both posts + debt repayment.
        obs_locked.cancel_locked = false;
        let unlocked_res = build_conservative_turn(base.clone(), &obs_locked, &cfg)?;
        assert_eq!(unlocked_res.market_actions.len(), 4);
        assert_eq!(
            unlocked_res.bundle.debt_repayment_cred,
            inflated_excess - probe_lock
        );

        // Under `cancel_locked == true`: CancelOffers are pre-dropped, no refunds are credited,
        // both floor-breaching PostOffers are rejected, and debt_repayment_cred drops to 0.
        obs_locked.cancel_locked = true;
        let locked_res = build_conservative_turn(base, &obs_locked, &cfg)?;
        assert!(
            locked_res.market_actions.is_empty(),
            "expected no CancelOffer or floor-breaching PostOffer when cancel_locked=true, got: {:?}",
            locked_res.market_actions
        );
        assert_eq!(locked_res.bundle.debt_repayment_cred, 0);
        Ok(())
    }
}
