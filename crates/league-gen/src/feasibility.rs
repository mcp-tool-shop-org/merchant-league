//! Three-invariant linear-programming feasibility filter for chiral ring tables.
//!
//! Proves on every candidate [`RingTable`]:
//! 1. **Zero 2-seat autarky:** every unordered seat pair `{i, j}` has no internal
//!    converter chain capable of supplying either seat's upkeep good (checked both
//!    structurally via [`pair_has_structural_autarky`] and quantitatively via
//!    [`coalition_upkeep_coverage`]).
//! 2. **Strict aggregate converter surplus:** full-table conversion covers 100%
//!    of mandatory upkeep with net refined surplus exceeding `min_surplus_ratio`.
//! 3. **Seat expected-value balance:** expected seat values per turn (computed via
//!    [`EvMethod::ShadowPrice`] by default per `docs/design-v2.md` §1.5, or
//!    [`EvMethod::Shapley`] when selected) fall within `±config.ev_tolerance`
//!    of the table mean, and every seat's exact `2^N` sub-coalition Shapley value
//!    lies within `±SHAPLEY_GUARD_MAX_REL_DEV` (`7%`) of the seats' Shapley mean.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::empirical::{
    compute_ring_lp_pair_volumes, compute_rollout_grading, top_pair_share, verify_rollout_grading,
};
use crate::lp::{LpStatus, solve_lp};
use crate::schema::{
    BPS_SCALE, ConverterSpec, EvMethod, FeasibilityError, GeneratorConfig, HorizonShockKind,
    MAX_MANDATE_BONUS_VP, MIN_MANDATE_BONUS_VP, NUMERAIRE_CODE, PROJECT_CONCORDAT_ID, RingTable,
    SHAPLEY_GUARD_MAX_REL_DEV, bonus_vp_for_completion_bps,
};

const PAIR_COVERAGE_TOL: f64 = 1e-7;

/// Expected turn count of a season (midpoint of the `(24, 28)` close window in
/// `docs/design-v2.md` §6.2; linear `1 / 26.0` shock amortization is provisional,
/// calibrate in playtest 1).
const SEASON_EXPECTED_TURNS: f64 = 26.0;

/// Relative valuation weight assigned to unconverted raw salvage compared to mean refined
/// Syndicate Project value (provisional, calibrate in playtest 1).
const RAW_SALVAGE_PROJECT_FRACTION: f64 = 0.25;

/// Sub-coalition unmet-upkeep penalty multiplier used by [`EvMethod::Shapley`] (`1.10`;
/// provisional, calibrate in playtest 1).
const SHAPLEY_UPKEEP_PENALTY_MULT: f64 = 1.10;

/// Minimum *relative* clearing-price margin tolerance for per-converter value-added validation
/// (`B2.1`): a converter clears only if its margin exceeds `CONVERTER_MARGIN_REL_TOL *
/// margin_scale`, where `margin_scale` (see [`ConverterMarginDiag::margin_scale`]) is the
/// converter's own characteristic trade value. A fixed *absolute* floor (the pre-`#46` behaviour)
/// is not unit-scale invariant: restating a feasible table in per-amount form at an extreme unit
/// scale `S` rescales every converter's true margin by `S` as well, so an absolute floor would
/// spuriously reject tiny-`S` restatements of an otherwise-identical table (`#46`).
const CONVERTER_MARGIN_REL_TOL: f64 = 1e-9;

/// Per-converter value-added diagnostic evaluated at the shadow LP's objective and raw-salvage
/// coefficients (`B2.1`).
///
/// Uses the shadow LP's fixed objective price (`refined_project_value`) for outputs and its fixed
/// raw-salvage floor coefficient (`RAW_SALVAGE_PROJECT_FRACTION * mean_proj * (1.0 - decay_rate)`
/// grossed up by `1 + raw_export_tariff` for cross-seat inputs) rather than the LP's dual shadow
/// prices (which leave active uncapacitated converters at zero complementary-slackness margin).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConverterMarginDiag {
    /// Owning seat index (`0..N`).
    pub owner: u8,
    /// Converter index within `table.seats[owner].converters`.
    pub converter_index: usize,
    /// Whether this recipe is a secondary cross-converter (`false` = primary `(R_{i+1}, R_{i+2})` workshop).
    pub is_secondary: bool,
    /// Net value added per batch at Turn-1 baseline LP objective/salvage coefficients.
    pub baseline_clearing_margin: f64,
    /// Net value added per batch at shock-amortized season LP objective/salvage coefficients.
    pub season_clearing_margin: f64,
    /// Characteristic trade-value magnitude (the largest of the baseline/season output value and
    /// input cost) used to scale [`CONVERTER_MARGIN_REL_TOL`] into a per-converter floor that
    /// stays invariant across unit-scale restatements (`#46`).
    pub margin_scale: f64,
}

/// Certified LP metrics and optimal grand-coalition production plan for a [`RingTable`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeasibilityReport {
    /// Expected-value allocation method used to verify Invariant 3.
    pub ev_method: EvMethod,
    /// Maximum upkeep fraction satisfied internally by any 1-seat coalition (must be `0.0`).
    pub max_1seat_upkeep_coverage: f64,
    /// Maximum upkeep fraction satisfied internally by any 2-seat pair (must be `0.0`).
    pub max_2seat_upkeep_coverage: f64,
    /// Maximum upkeep fraction satisfied internally by any 3-seat bloc.
    pub max_3seat_upkeep_coverage: f64,
    /// Maximum upkeep fraction satisfied internally by any 4-seat bloc (when `N >= 5`).
    pub max_4seat_upkeep_coverage: Option<f64>,
    /// Total fundamental value of mandatory turn upkeep across all seats (Turn-1 unshocked baseline).
    pub total_upkeep_value: f64,
    /// Net refined Syndicate Project surplus value above all mandatory upkeep in the unshocked
    /// Turn-1 baseline LP (`solve_grand_surplus`, reference for Invariant 2).
    pub net_converter_surplus: f64,
    /// Exact shadow-price LP grand objective (shock-amortized season parameters plus raw salvage
    /// valuation). Under [`EvMethod::ShadowPrice`], `sum(seat_expected_values) == season_effective_net_surplus`
    /// holds identically by strong LP duality (`#26b`).
    pub season_effective_net_surplus: f64,
    /// Minimum clearing-price value-added margin across all table converters (`B2.1`).
    pub min_converter_clearing_margin: f64,
    /// Maximum unordered pair trade-volume share in the 1-turn optimal LP flow (`C6` table check).
    pub static_max_pair_share: f64,
    /// Measured ratio `net_converter_surplus / total_upkeep_value`.
    pub surplus_to_upkeep_ratio: f64,
    /// Per-seat expected value per turn under [`Self::ev_method`].
    pub seat_expected_values: Vec<f64>,
    /// Mean seat expected value.
    pub mean_seat_ev: f64,
    /// Maximum relative deviation `|(ev_i - mean) / mean|` across seats.
    pub max_relative_ev_deviation: f64,
    /// Optimal grand-coalition converter run counts matching table converter order.
    pub optimal_converter_runs: Vec<f64>,
}

/// Evaluates all structural rules, C6 top-pair share cap, the three LP feasibility invariants
/// (including the 7% [`SHAPLEY_GUARD_MAX_REL_DEV`] sub-coalition Shapley guard across every
/// [`EvMethod`]), and the `B2.2` scripted proxy rollout gate using `&table.config`.
pub fn check_feasibility(table: &RingTable) -> Result<FeasibilityReport, FeasibilityError> {
    let config = &table.config;
    let converter_margins = validate_config_and_table(table, config)?;
    let min_converter_clearing_margin = converter_margins
        .iter()
        .map(|d| d.baseline_clearing_margin.min(d.season_clearing_margin))
        .fold(f64::INFINITY, f64::min);
    let n = table.seat_count.as_usize();

    // Fast structural pass for Invariant 1 before heavier LP solves: if any 1-seat or 2-seat
    // subset already has an internal converter path to upkeep, compute its LP coverage and reject.
    for i in 0..n {
        if pair_has_structural_autarky(table, i as u8, i as u8)? {
            let cov = coalition_upkeep_coverage(table, &[i as u8])?;
            return Err(FeasibilityError::PairCoversUpkeep {
                pair: (i as u8, i as u8),
                coverage_ratio: cov,
            });
        }
        for j in (i + 1)..n {
            if pair_has_structural_autarky(table, i as u8, j as u8)? {
                let cov = coalition_upkeep_coverage(table, &[i as u8, j as u8])?;
                return Err(FeasibilityError::PairCoversUpkeep {
                    pair: (i as u8, j as u8),
                    coverage_ratio: cov,
                });
            }
        }
    }

    // Invariant 2: strict aggregate converter surplus over mandatory upkeep.
    let (total_upkeep_value, net_converter_surplus, optimal_converter_runs) =
        solve_grand_surplus(table)?;
    let surplus_to_upkeep_ratio = if total_upkeep_value > 0.0 {
        net_converter_surplus / total_upkeep_value
    } else {
        0.0
    };
    if net_converter_surplus <= 0.0 || surplus_to_upkeep_ratio < config.min_surplus_ratio {
        return Err(FeasibilityError::InsufficientSurplus {
            net_surplus: net_converter_surplus,
            required_ratio: config.min_surplus_ratio,
            actual_ratio: surplus_to_upkeep_ratio,
        });
    }

    // Invariant 3: Seat expected values within `±config.ev_tolerance`, plus shadow-LP reference.
    // Under `EvMethod::Shapley`, retain `(shapley, max_relative_ev_deviation)` so the 7% Shapley
    // guard below reuses them without invoking `compute_shapley_seat_evs` a second time.
    let (seat_expected_values, season_effective_net_surplus, cached_shapley) =
        match config.ev_method {
            EvMethod::ShadowPrice => {
                let (evs, shadow_obj) = compute_shadow_price_allocation(table)?;
                (evs, shadow_obj, None)
            }
            EvMethod::Shapley => {
                let shapley = compute_shapley_seat_evs(table)?;
                let (_, shadow_obj) = compute_shadow_price_allocation(table)?;
                (shapley.clone(), shadow_obj, Some(shapley))
            }
        };
    let Some((mean_seat_ev, max_relative_ev_deviation)) =
        mean_and_max_relative_deviation(&seat_expected_values)
    else {
        return Err(FeasibilityError::SeatEvOutOfTolerance {
            max_relative_deviation: f64::INFINITY,
            tolerance: config.ev_tolerance,
            seat_evs: seat_expected_values,
        });
    };

    if max_relative_ev_deviation > config.ev_tolerance + 1e-9 {
        return Err(FeasibilityError::SeatEvOutOfTolerance {
            max_relative_deviation: max_relative_ev_deviation,
            tolerance: config.ev_tolerance,
            seat_evs: seat_expected_values,
        });
    }

    // Invariant 1 LP certification + 3-seat / 4-seat bloc bounds for the accepted report.
    let mut max_1seat = 0.0_f64;
    for i in 0..n {
        let cov = coalition_upkeep_coverage(table, &[i as u8])?;
        max_1seat = max_1seat.max(cov);
        if cov > PAIR_COVERAGE_TOL {
            return Err(FeasibilityError::PairCoversUpkeep {
                pair: (i as u8, i as u8),
                coverage_ratio: cov,
            });
        }
    }

    let mut max_2seat = 0.0_f64;
    for i in 0..n {
        for j in (i + 1)..n {
            let cov = coalition_upkeep_coverage(table, &[i as u8, j as u8])?;
            max_2seat = max_2seat.max(cov);
            if cov > PAIR_COVERAGE_TOL {
                return Err(FeasibilityError::PairCoversUpkeep {
                    pair: (i as u8, j as u8),
                    coverage_ratio: cov,
                });
            }
        }
    }

    // C6 table-level top-pair trade-volume share cap.
    let pair_volumes = compute_ring_lp_pair_volumes(table, &optimal_converter_runs);
    let (top_pair, static_max_pair_share) = top_pair_share(n, &pair_volumes);
    let cap = config
        .max_pair_share_cap
        .unwrap_or_else(|| table.seat_count.default_max_pair_share_cap());
    if static_max_pair_share > cap + 1e-9 {
        return Err(FeasibilityError::PairShareExceedsCap {
            pair: top_pair,
            share: static_max_pair_share,
            cap,
        });
    }

    let max_3seat = max_subset_coverage(table, n, 3)?;
    let max_4seat = if n >= 5 {
        Some(max_subset_coverage(table, n, 4)?)
    } else {
        None
    };

    let report = FeasibilityReport {
        ev_method: config.ev_method,
        max_1seat_upkeep_coverage: max_1seat,
        max_2seat_upkeep_coverage: max_2seat,
        max_3seat_upkeep_coverage: max_3seat,
        max_4seat_upkeep_coverage: max_4seat,
        total_upkeep_value,
        net_converter_surplus,
        season_effective_net_surplus,
        min_converter_clearing_margin,
        static_max_pair_share,
        surplus_to_upkeep_ratio,
        seat_expected_values,
        mean_seat_ev,
        max_relative_ev_deviation,
        optimal_converter_runs,
    };
    let grading = compute_rollout_grading(table, &report);
    verify_rollout_grading(table, &grading, cap)?;
    enforce_shapley_guard(
        table,
        cached_shapley.map(|evs| (evs, max_relative_ev_deviation)),
    )?;
    Ok(report)
}

fn mean_and_max_relative_deviation(values: &[f64]) -> Option<(f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let mean = values.iter().sum::<f64>() / (values.len() as f64);
    if !mean.is_finite() || mean <= 0.0 {
        return None;
    }
    let max_rel = values
        .iter()
        .map(|&ev| ((ev - mean) / mean).abs())
        .fold(0.0_f64, f64::max);
    if !max_rel.is_finite() {
        return None;
    }
    Some((mean, max_rel))
}

/// Enforces the 7% `SHAPLEY_GUARD_MAX_REL_DEV` sub-coalition guard across every `EvMethod`
/// (Director ruling, `2026-11-16`), reusing cached Shapley EVs when `EvMethod::Shapley` is
/// active so `compute_shapley_seat_evs` is never evaluated or counted twice.
fn enforce_shapley_guard(
    table: &RingTable,
    cached_shapley: Option<(Vec<f64>, f64)>,
) -> Result<(), FeasibilityError> {
    let (shapley_seat_evs, max_shapley_rel_dev) = match cached_shapley {
        Some(cached) => cached,
        None => {
            let shapley = compute_shapley_seat_evs(table)?;
            let Some((_, max_rel)) = mean_and_max_relative_deviation(&shapley) else {
                return Err(FeasibilityError::ShapleyGuardExceeded {
                    max_relative_deviation: f64::INFINITY,
                    max_allowed_deviation: SHAPLEY_GUARD_MAX_REL_DEV,
                    shapley_seat_evs: shapley,
                });
            };
            (shapley, max_rel)
        }
    };
    if max_shapley_rel_dev > SHAPLEY_GUARD_MAX_REL_DEV + 1e-9 {
        return Err(FeasibilityError::ShapleyGuardExceeded {
            max_relative_deviation: max_shapley_rel_dev,
            max_allowed_deviation: SHAPLEY_GUARD_MAX_REL_DEV,
            shapley_seat_evs,
        });
    }
    Ok(())
}

/// Computes per-converter Turn-1 baseline and shock-amortized season value-added margins (`B2.1`).
///
/// Prices outputs and inputs using the shadow LP's fixed objective coefficient (`refined_project_value`)
/// and fixed raw-salvage floor coefficient (`RAW_SALVAGE_PROJECT_FRACTION * mean_proj * (1.0 - decay_rate)`
/// grossed up by `1 + raw_export_tariff` for imported raw goods), **not** the LP's dual shadow prices
/// (at the optimal duals, active uncapacitated converters always earn zero margin by complementary
/// slackness).
pub fn compute_converter_clearing_margins(
    table: &RingTable,
) -> Result<Vec<ConverterMarginDiag>, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let eff = effective_season_params(table);
    let base_mean_proj = table
        .seats
        .iter()
        .map(|s| s.refined_project_value)
        .sum::<f64>()
        / (n as f64);
    let eff_mean_proj = eff.iter().map(|p| p.project_value).sum::<f64>() / (n as f64);
    let base_salvage_weight = RAW_SALVAGE_PROJECT_FRACTION * base_mean_proj;
    let eff_salvage_weight = RAW_SALVAGE_PROJECT_FRACTION * eff_mean_proj;

    let mut diags = Vec::new();
    for (idx, seat) in table.seats.iter().enumerate() {
        for (c_idx, conv) in seat.converters.iter().enumerate() {
            let mut base_in_cost = 0.0_f64;
            let mut eff_in_cost = 0.0_f64;
            for &(raw_g, amt) in &conv.inputs {
                let k = usize::from(raw_g);
                if amt <= 0.0 {
                    continue;
                }
                let base_mult = if k == idx {
                    1.0
                } else {
                    1.0 + table.seats[k].raw_export_tariff
                };
                let eff_mult = if k == idx {
                    1.0
                } else {
                    1.0 + eff[k].raw_tariff
                };
                let base_raw_price =
                    base_salvage_weight * (1.0 - table.seats[k].perishable_decay_rate);
                let eff_raw_price = eff_salvage_weight * (1.0 - eff[k].decay_rate);
                base_in_cost += amt * base_mult * base_raw_price;
                eff_in_cost += amt * eff_mult * eff_raw_price;
            }
            let base_out_val = conv.output_amount * seat.refined_project_value;
            let eff_out_val = conv.output_amount * eff[idx].project_value;
            let margin_scale = base_out_val
                .abs()
                .max(base_in_cost.abs())
                .max(eff_out_val.abs())
                .max(eff_in_cost.abs());
            diags.push(ConverterMarginDiag {
                owner: seat.seat,
                converter_index: c_idx,
                is_secondary: conv.is_secondary,
                baseline_clearing_margin: base_out_val - base_in_cost,
                season_clearing_margin: eff_out_val - eff_in_cost,
                margin_scale,
            });
        }
    }
    Ok(diags)
}

/// Exact structural check for whether pair `{i, j}` (`i <= j`, or `i == j` for 1-seat)
/// possesses any converter whose positive inputs and output satisfy an upkeep demand inside `{i, j}`.
pub fn pair_has_structural_autarky(
    table: &RingTable,
    i: u8,
    j: u8,
) -> Result<bool, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let ii = usize::from(i);
    let jj = usize::from(j);
    if ii >= n || jj >= n {
        return Err(FeasibilityError::InvalidTable(format!(
            "pair indices ({i}, {j}) out of range 0..{n}"
        )));
    }
    let upkeep_i = table.seats[ii].upkeep_good;
    let upkeep_j = table.seats[jj].upkeep_good;
    let need_i = table.seats[ii].upkeep_amount > 0.0;
    let need_j = table.seats[jj].upkeep_amount > 0.0;

    for seat in &table.seats {
        for conv in &seat.converters {
            if (conv.owner != i && conv.owner != j)
                || conv.output_amount <= 0.0
                || conv.max_runs_per_turn <= 0.0
            {
                continue;
            }
            let inputs_inside_pair = conv
                .inputs
                .iter()
                .all(|&(raw_g, amt)| amt <= 0.0 || raw_g == i || raw_g == j);
            let feeds_pair_upkeep = (need_i && conv.output_good == upkeep_i)
                || (need_j && conv.output_good == upkeep_j);
            if inputs_inside_pair && feeds_pair_upkeep {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Computes the exact maximum fraction `[0.0, 1.0]` of the coalition's combined
/// upkeep that `seats` can satisfy internally without trading outside `seats`.
pub fn coalition_upkeep_coverage(table: &RingTable, seats: &[u8]) -> Result<f64, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let mut active = vec![false; n];
    for &s in seats {
        let idx = usize::from(s);
        if idx >= n {
            return Err(FeasibilityError::InvalidTable(format!(
                "coalition seat index {s} out of range 0..{n}"
            )));
        }
        active[idx] = true;
    }

    let active_seats: Vec<usize> = (0..n).filter(|&i| active[i]).collect();
    let total_upkeep: f64 = active_seats
        .iter()
        .map(|&i| table.seats[i].upkeep_amount)
        .sum();
    if total_upkeep <= 0.0 {
        return Ok(0.0);
    }

    let active_convs: Vec<&ConverterSpec> = table
        .seats
        .iter()
        .flat_map(|s| s.converters.iter())
        .filter(|conv| {
            active[usize::from(conv.owner)]
                && conv
                    .inputs
                    .iter()
                    .all(|&(raw_g, amt)| amt <= 0.0 || active[usize::from(raw_g)])
        })
        .collect();

    // `q_scale` carries *only* the "quantity-type" free variables below (the per-seat satisfied
    // amount `f_pos`) to a characteristic magnitude close to every physical amount in this LP
    // (`raw_yield_per_turn`/`upkeep_amount`/converter `inputs`/`output_amount`), by scaling
    // `f_pos`'s own structural (`±1`-style) row coefficients by `q_scale` instead of leaving them
    // literally `1.0`. This is an exact column (variable) substitution `f_pos_true = q_scale *
    // f_pos_internal`: every physical-amount coefficient/RHS below (`amt`, `output_amount`,
    // `raw_yield_per_turn`, `upkeep_amount`, `max_runs_per_turn` via [`effective_scaled_cap`])
    // stays at its literal, unscaled value, so the matrix never mixes an `O(1)` structural
    // coefficient against an extreme-magnitude physical quantity in the same row — the failure
    // mode diagnosed in `#46` (that mixing is what defeated even row/column-equilibrated solving).
    // `coalition_upkeep_coverage` never extracts `f_pos`'s own value (only the dimensionless
    // `sol.objective` ratio, which already cancels `q_scale` via `total_upkeep_scaled` below), so
    // no unscale step is needed on the way out.
    let q_scale = quantity_scale(table);
    let num_conv = active_convs.len();
    let num_s = active_seats.len();
    let num_vars = num_conv + num_s;
    let mut a = Vec::new();
    let mut b = Vec::new();

    for (c_idx, conv) in active_convs.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        row[c_idx] = 1.0;
        a.push(row);
        b.push(effective_scaled_cap(table, conv, q_scale));
    }

    for (pos, &s) in active_seats.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        row[num_conv + pos] = q_scale;
        a.push(row);
        let producer_in_s = active_convs
            .iter()
            .any(|conv| conv.output_good == table.seats[s].upkeep_good);
        b.push(if producer_in_s {
            table.seats[s].upkeep_amount
        } else {
            0.0
        });
    }

    for &k in &active_seats {
        let seat_k = &table.seats[k];
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in active_convs.iter().enumerate() {
            for &(raw_g, amt) in &conv.inputs {
                if usize::from(raw_g) == k && amt > 0.0 {
                    let tariff_mult = if usize::from(conv.owner) == k {
                        1.0
                    } else {
                        1.0 + seat_k.raw_export_tariff
                    };
                    row[c_idx] += amt * tariff_mult;
                }
            }
        }
        a.push(row);
        b.push(seat_k.raw_yield_per_turn);
    }

    for m in 0..n {
        let has_conv = active_convs
            .iter()
            .any(|conv| usize::from(conv.output_good) == m);
        let has_consumer = active_seats
            .iter()
            .any(|&s| usize::from(table.seats[s].upkeep_good) == m);
        if !has_conv && !has_consumer {
            continue;
        }
        let seat_m = &table.seats[m];
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in active_convs.iter().enumerate() {
            if usize::from(conv.output_good) == m {
                row[c_idx] -= conv.output_amount;
            }
        }
        for (pos, &s) in active_seats.iter().enumerate() {
            if usize::from(table.seats[s].upkeep_good) == m {
                let tariff_mult = if s == m {
                    1.0
                } else {
                    1.0 + seat_m.refined_export_tariff
                };
                row[num_conv + pos] += tariff_mult * q_scale;
            }
        }
        a.push(row);
        b.push(0.0);
    }

    let total_upkeep_scaled = total_upkeep / q_scale;
    let mut c = vec![0.0; num_vars];
    for cell in &mut c[num_conv..num_vars] {
        *cell = 1.0 / total_upkeep_scaled;
    }

    match solve_lp(&a, &b, &c).map_err(|e| FeasibilityError::SolverFailure(e.0))? {
        LpStatus::Optimal(sol) => Ok(sol.objective.clamp(0.0, 1.0)),
        LpStatus::Infeasible => Err(FeasibilityError::SolverFailure(
            "coalition upkeep LP reported infeasible despite zero-run feasibility".to_owned(),
        )),
        LpStatus::Unbounded => Err(FeasibilityError::SolverFailure(
            "coalition upkeep LP reported unbounded".to_owned(),
        )),
    }
}

/// Detailed shadow-price LP solution for a [`RingTable`], exposing both seat EVs and the
/// primal/dual vectors used to evaluate per-seat G1 best-trade orderings (`D1` / `D2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowPriceDetails {
    /// Per-seat expected value per turn (`sum == season_effective_net_surplus`).
    pub seat_expected_values: Vec<f64>,
    /// Exact shadow LP grand objective (`sol.objective * q_scale`).
    pub season_effective_net_surplus: f64,
    /// Optimal converter run counts in `flatten_converters(table)` order (`x_c * q_scale`).
    pub converter_runs: Vec<f64>,
    /// Shadow LP duals on converter capacity rows `0..num_conv`.
    pub converter_cap_duals: Vec<f64>,
    /// Shadow LP duals on raw balance rows `num_conv..num_conv + N`.
    pub raw_shadow_prices: Vec<f64>,
    /// Shadow LP duals on refined balance rows `num_conv + N..num_conv + 2*N`.
    pub refined_shadow_prices: Vec<f64>,
}

/// Role of a trade option in a seat's G1 item 2 best-trade ordering (`D1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TradeOptionRole {
    /// Operating one of the seat's own Tier-2 converters (`x_c * y_cap[c]`).
    Own,
    /// Supplying raw good `R_i` into a foreign seat's active converter.
    Supply,
}

/// Ring-relative label identifying one best-trade option for a seat under `D1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TradeOptionLabel {
    /// Ring-relative owner offset `(owner - seat) mod N` (`0` for own converters).
    pub owner_offset: u8,
    /// Whether the converter is secondary (`true`) or primary (`false`).
    pub is_secondary: bool,
    /// Whether this option represents own capacity rent or foreign raw supply.
    pub role: TradeOptionRole,
}

/// Summary of G1 item 2 ring-relative best-trade orderings (`D1`, top-1, and `D2`) for a [`RingTable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableTradeOrderings {
    /// Per-seat top-3 ring-relative labels ordered descending by shadow-LP value (`D1`).
    pub seat_top3_d1: Vec<Vec<TradeOptionLabel>>,
    /// Minimum count of strictly positive options (`> 1e-9 * seat_max`) across all seats.
    pub min_positive_options_per_seat: usize,
    /// True iff every seat has `>= 3` positive options and all `N` seats' top-3 orderings differ (`D1`).
    pub d1_all_seats_distinct: bool,
    /// True iff every seat has `>= 1` positive option and all `N` seats' `#1` options differ (report-only).
    pub top1_all_seats_distinct: bool,
    /// True iff every seat has non-empty capacity-positive own converters and all `N` orderings differ (`D2`, report-only).
    pub d2_all_seats_distinct: bool,
}

/// Computes competitive/cooperative LP-dual shadow-price seat expected values per turn
/// (`docs/design-v2.md` §1.5), satisfying strong duality `sum(ev_i) == season_effective_net_surplus`
/// against the shock-amortized shadow LP objective (`#26b`).
pub fn compute_shadow_price_seat_evs(table: &RingTable) -> Result<Vec<f64>, FeasibilityError> {
    compute_shadow_price_allocation(table).map(|(seat_evs, _)| seat_evs)
}

/// Computes both per-seat shadow-price expected values and the exact shadow LP grand objective
/// (`season_effective_net_surplus = sol.objective * q_scale`) for which strong duality holds
/// (`sum(seat_evs) == season_effective_net_surplus` to numerical precision, `#26b`).
pub fn compute_shadow_price_allocation(
    table: &RingTable,
) -> Result<(Vec<f64>, f64), FeasibilityError> {
    let details = solve_shadow_price_details(table)?;
    Ok((
        details.seat_expected_values,
        details.season_effective_net_surplus,
    ))
}

/// Solves the shock-amortized grand shadow LP and returns per-seat EVs together with the exact
/// primal converter run counts and dual vectors (`converter_cap_duals`, `raw_shadow_prices`,
/// `refined_shadow_prices`) selected identically to [`compute_shadow_price_allocation`].
pub fn solve_shadow_price_details(
    table: &RingTable,
) -> Result<ShadowPriceDetails, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let converters = flatten_converters(table);
    let eff = effective_season_params(table);
    let mean_proj = eff.iter().map(|p| p.project_value).sum::<f64>() / (n as f64);

    // `q_scale` carries *only* the "quantity-type" free variables `p_0..p_{N-1}` (net refined
    // project surplus) and `r_0..r_{N-1}` (raw salvage) to a characteristic magnitude close to
    // every physical amount in this LP, via the same exact column substitution documented on
    // [`solve_grand_surplus`]/[`coalition_upkeep_coverage`] (`#46`). Converter run counts
    // `x_0..x_{C-1}` and every physical amount/price coefficient stay at their literal, unscaled
    // (true) values, so [`crate::lp::solve_lp`] is handed an internally self-consistent-per-row
    // matrix and returns an already-true-scale primal/dual/objective directly — no further
    // multiply-/divide-back by `q_scale` anywhere below.
    let q_scale = eff_quantity_scale(table, &eff);
    let num_conv = converters.len();
    // Variables: x_0..x_{C-1} (converter runs), p_0..p_{N-1} (surplus projects), r_0..r_{N-1} (raw salvage).
    let p_off = num_conv;
    let r_off = num_conv + n;
    let num_vars = r_off + n;

    let mut a = Vec::new();
    let mut b = Vec::new();
    let mut cap_true = Vec::with_capacity(num_conv);

    // Rows 0..C: converter capacity bounds `x_c <= max_runs_c` (true run-count units).
    for conv in &converters {
        let cap = effective_scaled_cap_with_eff(table, &eff, conv, q_scale);
        cap_true.push(cap);
        let mut row = vec![0.0; num_vars];
        row[cap_true.len() - 1] = 1.0;
        a.push(row);
        b.push(cap);
    }

    // Rows C..C+N: raw material balances `sum_c A_{c,k} x_c + q_scale*r_k <= raw_yield_k` (true).
    for k in 0..n {
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in converters.iter().enumerate() {
            for &(raw_g, amt) in &conv.inputs {
                if usize::from(raw_g) == k && amt > 0.0 {
                    let mult = if usize::from(conv.owner) == k {
                        1.0
                    } else {
                        1.0 + eff[k].raw_tariff
                    };
                    row[c_idx] += amt * mult;
                }
            }
        }
        row[r_off + k] = q_scale;
        a.push(row);
        b.push(eff[k].raw_yield);
    }

    // Rows C+N..C+2N: refined project balances
    // `-sum_{out=m} out_c x_c + q_scale*p_m <= -upkeep_reqs[m]` (true).
    let mut upkeep_reqs_unscaled = vec![0.0_f64; n];
    for (s, seat_s) in table.seats.iter().enumerate() {
        let m = usize::from(seat_s.upkeep_good);
        let mult = if s == m {
            1.0
        } else {
            1.0 + eff[m].refined_tariff
        };
        upkeep_reqs_unscaled[m] += seat_s.upkeep_amount * mult;
    }

    for (m, &req) in upkeep_reqs_unscaled.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in converters.iter().enumerate() {
            if usize::from(conv.output_good) == m {
                row[c_idx] -= conv.output_amount;
            }
        }
        row[p_off + m] = q_scale;
        a.push(row);
        b.push(-req);
    }

    let raw_salvage_weight = RAW_SALVAGE_PROJECT_FRACTION * mean_proj;
    let mut c = vec![0.0; num_vars];
    for m in 0..n {
        c[p_off + m] = eff[m].project_value * q_scale;
        c[r_off + m] = raw_salvage_weight * (1.0 - eff[m].decay_rate) * q_scale;
    }

    let sol = match solve_lp(&a, &b, &c).map_err(|e| FeasibilityError::SolverFailure(e.0))? {
        LpStatus::Optimal(sol) => sol,
        LpStatus::Infeasible => {
            let total_upkeep_value: f64 = upkeep_reqs_unscaled
                .iter()
                .enumerate()
                .map(|(m, &req)| req * eff[m].project_value)
                .sum();
            return Err(FeasibilityError::InsufficientSurplus {
                net_surplus: -total_upkeep_value,
                required_ratio: 0.0,
                actual_ratio: 0.0,
            });
        }
        LpStatus::Unbounded => {
            return Err(FeasibilityError::SolverFailure(
                "shadow-price grand LP reported unbounded".to_owned(),
            ));
        }
    };

    // Build each seat's dual valuation functional `a_i` so `ev[i] = sum_row a_i[row] * y[row]`
    // and `sum_i a_i == unscaled b` identically. `y` (from [`crate::lp::solve_lp`]) and every
    // coefficient below are already true-scale (`#46`: the LP above is self-consistent per row
    // without any blanket row rescaling, so no `q_scale` multiply-/divide-back is needed here).
    let m_rows = b.len();
    let mut seat_dual_coeffs = vec![vec![0.0_f64; m_rows]; n];
    let raw_row_off = num_conv;
    let ref_row_off = num_conv + n;

    for (c_idx, conv) in converters.iter().enumerate() {
        seat_dual_coeffs[usize::from(conv.owner)][c_idx] += cap_true[c_idx];
    }
    for (k, eff_k) in eff.iter().enumerate() {
        seat_dual_coeffs[k][raw_row_off + k] += eff_k.raw_yield;
    }
    for (s, seat_s) in table.seats.iter().enumerate() {
        let m = usize::from(seat_s.upkeep_good);
        let mult = if s == m {
            1.0
        } else {
            1.0 + eff[m].refined_tariff
        };
        seat_dual_coeffs[s][ref_row_off + m] -= seat_s.upkeep_amount * mult;
    }

    // Check strict primal non-degeneracy: if any basis constraint/variable is degenerate,
    // multiple optimal dual vectors exist (e.g., exact `in_a == in_b` on even-N symmetric tables).
    // Select the minimum-dispersion dual vector inside the exact optimal dual face `D*`.
    let y = if is_primal_degenerate(&a, &b, &sol.primal) {
        select_balanced_optimal_dual(&a, &b, &c, sol.objective, &seat_dual_coeffs)?
            .unwrap_or(sol.dual)
    } else {
        sol.dual
    };

    let seat_evs = seat_dual_coeffs
        .iter()
        .map(|coeffs| {
            coeffs
                .iter()
                .zip(y.iter())
                .map(|(&a_r, &y_r)| a_r * y_r)
                .sum()
        })
        .collect();

    Ok(ShadowPriceDetails {
        seat_expected_values: seat_evs,
        season_effective_net_surplus: sol.objective,
        converter_runs: sol.primal[..num_conv].to_vec(),
        converter_cap_duals: y[..num_conv].to_vec(),
        raw_shadow_prices: y[raw_row_off..ref_row_off].to_vec(),
        refined_shadow_prices: y[ref_row_off..ref_row_off + n].to_vec(),
    })
}

/// Evaluates Opus A-2 ring-relative per-seat best-trade orderings (`D1`, top-1, and `D2`) at the
/// shadow LP primal/dual solution from [`solve_shadow_price_details`].
pub fn compute_seat_trade_orderings(
    table: &RingTable,
) -> Result<TableTradeOrderings, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let details = solve_shadow_price_details(table)?;
    let converters = flatten_converters(table);

    let mut seat_top3_d1 = Vec::with_capacity(n);
    let mut seat_top1 = Vec::with_capacity(n);
    let mut seat_d2 = Vec::with_capacity(n);
    let mut min_positive_options_per_seat = usize::MAX;
    let mut all_have_d2 = true;

    for i in 0..n {
        let mut options: Vec<(TradeOptionLabel, f64)> = Vec::new();
        let mut d2_own: Vec<(bool, f64)> = Vec::new();
        let y_raw_i = details.raw_shadow_prices[i];
        let tariff_mult = 1.0 + table.seats[i].raw_export_tariff;

        for (c_idx, conv) in converters.iter().enumerate() {
            let x_c = details.converter_runs[c_idx];
            if usize::from(conv.owner) == i {
                let y_cap_c = details.converter_cap_duals[c_idx];
                options.push((
                    TradeOptionLabel {
                        owner_offset: 0,
                        is_secondary: conv.is_secondary,
                        role: TradeOptionRole::Own,
                    },
                    x_c * y_cap_c,
                ));
                if y_cap_c > 1e-9 {
                    d2_own.push((conv.is_secondary, y_cap_c));
                }
            } else {
                let qty: f64 = conv
                    .inputs
                    .iter()
                    .filter(|&&(raw_g, amt)| usize::from(raw_g) == i && amt > 0.0)
                    .map(|&(_, amt)| amt)
                    .sum();
                if qty > 0.0 {
                    let owner_offset = ((usize::from(conv.owner) + n - i) % n) as u8;
                    options.push((
                        TradeOptionLabel {
                            owner_offset,
                            is_secondary: conv.is_secondary,
                            role: TradeOptionRole::Supply,
                        },
                        x_c * qty * tariff_mult * y_raw_i,
                    ));
                }
            }
        }

        let seat_max = options.iter().map(|(_, v)| *v).fold(0.0_f64, f64::max);
        let cutoff = (1e-9 * seat_max).max(1e-15);
        let mut positive: Vec<(TradeOptionLabel, f64)> =
            options.into_iter().filter(|&(_, v)| v > cutoff).collect();
        positive.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        min_positive_options_per_seat = min_positive_options_per_seat.min(positive.len());
        let top3: Vec<TradeOptionLabel> = positive.iter().take(3).map(|&(lbl, _)| lbl).collect();
        if let Some(&first) = top3.first() {
            seat_top1.push(first);
        }
        seat_top3_d1.push(top3);

        if d2_own.is_empty() {
            all_have_d2 = false;
        } else {
            d2_own.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            seat_d2.push(
                d2_own
                    .into_iter()
                    .map(|(is_sec, _)| is_sec)
                    .collect::<Vec<_>>(),
            );
        }
    }

    if min_positive_options_per_seat == usize::MAX {
        min_positive_options_per_seat = 0;
    }
    let unique_d1: HashSet<&[TradeOptionLabel]> = seat_top3_d1.iter().map(Vec::as_slice).collect();
    let d1_all_seats_distinct = min_positive_options_per_seat >= 3 && unique_d1.len() == n;
    let unique_top1: HashSet<TradeOptionLabel> = seat_top1.iter().copied().collect();
    let top1_all_seats_distinct = seat_top1.len() == n && unique_top1.len() == n;
    let d2_all_seats_distinct = if all_have_d2 {
        let unique_d2: HashSet<&[bool]> = seat_d2.iter().map(Vec::as_slice).collect();
        unique_d2.len() == n
    } else {
        false
    };

    Ok(TableTradeOrderings {
        seat_top3_d1,
        min_positive_options_per_seat,
        d1_all_seats_distinct,
        top1_all_seats_distinct,
        d2_all_seats_distinct,
    })
}

fn is_primal_degenerate(a: &[Vec<f64>], b: &[f64], primal: &[f64]) -> bool {
    // Purely relative to this table's own `b` magnitude (never floored at a fixed absolute `1.0`)
    // so the degenerate-basis heuristic stays scale-invariant across extreme per-amount unit
    // restatements (`#46`); `b`'s own characteristic scale is the right reference here since
    // every row of every LP in this module is already internally self-consistent in magnitude.
    let max_rhs = b.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
    let pos_tol = 1e-7 * max_rhs;
    let pos_primals = primal.iter().filter(|&&x| x > pos_tol).count();
    let pos_slacks = a
        .iter()
        .zip(b.iter())
        .filter(|(row, bi)| {
            let lhs: f64 = row
                .iter()
                .zip(primal.iter())
                .map(|(&aij, &xj)| aij * xj)
                .sum();
            (*bi - lhs) > pos_tol
        })
        .count();
    pos_primals + pos_slacks < b.len()
}

fn select_balanced_optimal_dual(
    a: &[Vec<f64>],
    b: &[f64],
    c: &[f64],
    primal_obj_true: f64,
    seat_dual_coeffs: &[Vec<f64>],
) -> Result<Option<Vec<f64>>, FeasibilityError> {
    let m_rows = b.len();
    let num_vars = c.len();
    let n_seats = seat_dual_coeffs.len();
    if n_seats == 0 {
        return Ok(None);
    }

    // Variables: y_0..y_{m_rows-1}, d >= 0 (max seat-EV deviation, true objective units).
    let d_col = m_rows;
    let lp_vars = m_rows + 1;
    let mut lp_a = Vec::with_capacity(num_vars + 1 + 2 * n_seats);
    let mut lp_b = Vec::with_capacity(num_vars + 1 + 2 * n_seats);

    // 1. Dual feasibility: -A^T y <= -c
    for (j, &cj) in c.iter().enumerate() {
        let mut row = vec![0.0; lp_vars];
        for (i, a_row) in a.iter().enumerate() {
            row[i] = -a_row[j];
        }
        lp_a.push(row);
        lp_b.push(-cj);
    }

    // 2. Optimality cut: b^T y <= primal_obj_true + cut_tol. Purely relative to
    // `primal_obj_true` (never floored at a fixed absolute `1.0`) so the cut stays scale-invariant
    // across extreme per-amount unit restatements (`#46`); `primal_obj_true` is strictly positive
    // for every table that reaches this helper (Invariant 2 already certified net surplus > 0).
    let cut_tol = 1e-7 * primal_obj_true.abs();
    let mut cut_row = vec![0.0; lp_vars];
    cut_row[..m_rows].copy_from_slice(b);
    lp_a.push(cut_row);
    lp_b.push(primal_obj_true + cut_tol);

    // 3. Minimax seat EV spread around the fixed dual mean: |ev_i(y) - mean| <= d. `a`, `b`, `c`,
    // and `seat_dual_coeffs` are all already true-scale (`#46`), so `y` solved here is too.
    let mean_true = primal_obj_true / (n_seats as f64);
    for coeffs in seat_dual_coeffs {
        let mut upper = vec![0.0; lp_vars];
        let mut lower = vec![0.0; lp_vars];
        for i in 0..m_rows {
            upper[i] = coeffs[i];
            lower[i] = -coeffs[i];
        }
        upper[d_col] = -1.0;
        lower[d_col] = -1.0;
        lp_a.push(upper);
        lp_b.push(mean_true);
        lp_a.push(lower);
        lp_b.push(-mean_true);
    }

    let mut lp_c = vec![0.0; lp_vars];
    lp_c[d_col] = -1.0;

    match solve_lp(&lp_a, &lp_b, &lp_c) {
        Ok(LpStatus::Optimal(sol)) => Ok(Some(sol.primal[..m_rows].to_vec())),
        Ok(LpStatus::Infeasible | LpStatus::Unbounded) | Err(_) => Ok(None),
    }
}

/// Computes exact `2^N` sub-coalition LP Shapley seat expected values per turn.
pub fn compute_shapley_seat_evs(table: &RingTable) -> Result<Vec<f64>, FeasibilityError> {
    let n = validate_index_bounds(table)?;
    let converters = flatten_converters(table);
    let eff = effective_season_params(table);
    let total_masks = 1usize << n;
    let mut coalition_values = vec![0.0_f64; total_masks];
    let q_scale = eff_quantity_scale(table, &eff);

    let mean_proj = eff.iter().map(|p| p.project_value).sum::<f64>() / (n as f64);

    for (mask, slot) in coalition_values.iter_mut().enumerate().skip(1) {
        *slot = evaluate_coalition_net_equity(table, &converters, &eff, mean_proj, mask, q_scale)?;
    }

    let mut fact = vec![1.0_f64; n + 1];
    for k in 1..=n {
        fact[k] = fact[k - 1] * (k as f64);
    }
    let n_fact = fact[n];

    let mut shapley = vec![0.0_f64; n];
    for (i, ev_i) in shapley.iter_mut().enumerate() {
        let bit = 1usize << i;
        let mut sum = 0.0_f64;
        for s_mask in 0..total_masks {
            if (s_mask & bit) != 0 {
                continue;
            }
            let s_len = s_mask.count_ones() as usize;
            let weight = (fact[s_len] * fact[n - s_len - 1]) / n_fact;
            let marginal = coalition_values[s_mask | bit] - coalition_values[s_mask];
            sum += weight * marginal;
        }
        *ev_i = sum;
    }

    Ok(shapley)
}

fn max_subset_coverage(table: &RingTable, n: usize, k: usize) -> Result<f64, FeasibilityError> {
    let mut best = 0.0_f64;
    for mask in 1usize..(1usize << n) {
        if mask.count_ones() as usize != k {
            continue;
        }
        let seats: Vec<u8> = (0..n)
            .filter(|&i| (mask & (1 << i)) != 0)
            .map(|i| i as u8)
            .collect();
        let cov = coalition_upkeep_coverage(table, &seats)?;
        best = best.max(cov);
    }
    Ok(best)
}

fn solve_grand_surplus(table: &RingTable) -> Result<(f64, f64, Vec<f64>), FeasibilityError> {
    let n = table.seat_count.as_usize();
    let converters = flatten_converters(table);
    let num_conv = converters.len();
    // `q_scale` carries *only* the "quantity-type" net-surplus free variables `s_0..s_{N-1}`
    // below to a characteristic magnitude close to every physical amount in this LP (an exact
    // column substitution `s_m_true = q_scale * s_m_internal`, see `coalition_upkeep_coverage`
    // for the full rationale); converter run counts `x_0..x_{C-1}` and every physical
    // amount/price coefficient stay at their literal, unscaled values (`#46`).
    let q_scale = quantity_scale(table);
    // Variables: x_0..x_{C-1} (converter runs), s_0..s_{N-1} (net refined surplus per good).
    let num_vars = num_conv + n;
    let mut a = Vec::new();
    let mut b = Vec::new();

    for (c_idx, conv) in converters.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        row[c_idx] = 1.0;
        a.push(row);
        b.push(effective_scaled_cap(table, conv, q_scale));
    }

    for (k, seat_k) in table.seats.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in converters.iter().enumerate() {
            for &(raw_g, amt) in &conv.inputs {
                if usize::from(raw_g) == k && amt > 0.0 {
                    let tariff_mult = if usize::from(conv.owner) == k {
                        1.0
                    } else {
                        1.0 + seat_k.raw_export_tariff
                    };
                    row[c_idx] += amt * tariff_mult;
                }
            }
        }
        a.push(row);
        b.push(seat_k.raw_yield_per_turn);
    }

    let mut upkeep_reqs_unscaled = vec![0.0; n];
    for (s, seat_s) in table.seats.iter().enumerate() {
        let m = usize::from(seat_s.upkeep_good);
        let tariff_mult = if s == m {
            1.0
        } else {
            1.0 + table.seats[m].refined_export_tariff
        };
        upkeep_reqs_unscaled[m] += seat_s.upkeep_amount * tariff_mult;
    }

    let mut total_upkeep_value = 0.0;
    for (m, &req_unscaled) in upkeep_reqs_unscaled.iter().enumerate() {
        total_upkeep_value += req_unscaled * table.seats[m].refined_project_value;
        let mut le_row = vec![0.0; num_vars];
        let mut ge_row = vec![0.0; num_vars];
        for (c_idx, conv) in converters.iter().enumerate() {
            if usize::from(conv.output_good) == m {
                le_row[c_idx] += conv.output_amount;
                ge_row[c_idx] -= conv.output_amount;
            }
        }
        le_row[num_conv + m] = -q_scale;
        ge_row[num_conv + m] = q_scale;
        a.push(le_row);
        b.push(req_unscaled);
        a.push(ge_row);
        b.push(-req_unscaled);
    }

    let mut c = vec![0.0; num_vars];
    for (m, seat_m) in table.seats.iter().enumerate() {
        c[num_conv + m] = seat_m.refined_project_value * q_scale;
    }

    match solve_lp(&a, &b, &c).map_err(|e| FeasibilityError::SolverFailure(e.0))? {
        LpStatus::Optimal(sol) => Ok((
            total_upkeep_value,
            sol.objective,
            sol.primal[..num_conv].to_vec(),
        )),
        LpStatus::Infeasible => Err(FeasibilityError::InsufficientSurplus {
            net_surplus: -total_upkeep_value,
            required_ratio: 0.0,
            actual_ratio: 0.0,
        }),
        LpStatus::Unbounded => Err(FeasibilityError::SolverFailure(
            "grand surplus LP reported unbounded".to_owned(),
        )),
    }
}

struct EffectiveSeatParams {
    raw_yield: f64,
    raw_tariff: f64,
    refined_tariff: f64,
    decay_rate: f64,
    project_value: f64,
}

fn effective_season_params(table: &RingTable) -> Vec<EffectiveSeatParams> {
    let n = table.seat_count.as_usize();
    let mut params: Vec<EffectiveSeatParams> = table
        .seats
        .iter()
        .map(|s| EffectiveSeatParams {
            raw_yield: s.raw_yield_per_turn,
            raw_tariff: s.raw_export_tariff,
            refined_tariff: s.refined_export_tariff,
            decay_rate: s.perishable_decay_rate,
            project_value: s.refined_project_value,
        })
        .collect();

    for shock in &table.shocks {
        let idx = usize::from(shock.target_seat);
        if idx >= n {
            continue;
        }
        let p = &mut params[idx];
        match shock.kind {
            HorizonShockKind::SupplyFreeze => {
                p.raw_yield *= (1.0 - shock.magnitude / SEASON_EXPECTED_TURNS).max(0.1);
            }
            HorizonShockKind::TariffHoliday => {
                let factor = (1.0 - shock.magnitude / SEASON_EXPECTED_TURNS).max(0.0);
                p.raw_tariff *= factor;
                p.refined_tariff *= factor;
            }
            HorizonShockKind::DemandSurge => {
                p.project_value *= 1.0 + (2.0 * shock.magnitude) / SEASON_EXPECTED_TURNS;
            }
            HorizonShockKind::SpoilageSpike => {
                p.decay_rate = (p.decay_rate
                    + shock.magnitude * (1.0 - p.decay_rate) / SEASON_EXPECTED_TURNS)
                    .min(0.99);
            }
        }
    }

    params
}

fn evaluate_coalition_net_equity(
    table: &RingTable,
    converters: &[&ConverterSpec],
    eff: &[EffectiveSeatParams],
    mean_proj: f64,
    mask: usize,
    q_scale: f64,
) -> Result<f64, FeasibilityError> {
    let n = table.seat_count.as_usize();
    let in_s = |seat: usize| (mask & (1usize << seat)) != 0;
    let active_seats: Vec<usize> = (0..n).filter(|&s| in_s(s)).collect();
    let active_convs: Vec<&ConverterSpec> = converters
        .iter()
        .copied()
        .filter(|conv| {
            in_s(usize::from(conv.owner))
                && conv
                    .inputs
                    .iter()
                    .all(|&(g, amt)| amt <= 0.0 || in_s(usize::from(g)))
        })
        .collect();

    let num_conv = active_convs.len();
    let num_s = active_seats.len();
    let f_off = num_conv;
    let p_off = f_off + num_s;
    let r_off = p_off + num_s;
    let num_vars = r_off + num_s;

    let mut a = Vec::new();
    let mut b = Vec::new();

    for (c_idx, conv) in active_convs.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        row[c_idx] = 1.0;
        a.push(row);
        b.push(effective_scaled_cap_with_eff(table, eff, conv, q_scale));
    }

    for (pos, &s) in active_seats.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        row[f_off + pos] = q_scale;
        let producer_in_s = in_s(usize::from(table.seats[s].upkeep_good));
        a.push(row);
        b.push(if producer_in_s {
            table.seats[s].upkeep_amount
        } else {
            0.0
        });
    }

    for (pos, &k) in active_seats.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in active_convs.iter().enumerate() {
            for &(raw_g, amt) in &conv.inputs {
                if usize::from(raw_g) == k && amt > 0.0 {
                    let mult = if usize::from(conv.owner) == k {
                        1.0
                    } else {
                        1.0 + eff[k].raw_tariff
                    };
                    row[c_idx] += amt * mult;
                }
            }
        }
        row[r_off + pos] = q_scale;
        a.push(row);
        b.push(eff[k].raw_yield);
    }

    for (m_pos, &m) in active_seats.iter().enumerate() {
        let mut row = vec![0.0; num_vars];
        for (c_idx, conv) in active_convs.iter().enumerate() {
            if usize::from(conv.output_good) == m {
                row[c_idx] -= conv.output_amount;
            }
        }
        for (s_pos, &s) in active_seats.iter().enumerate() {
            if usize::from(table.seats[s].upkeep_good) == m {
                let mult = if s == m {
                    1.0
                } else {
                    1.0 + eff[m].refined_tariff
                };
                row[f_off + s_pos] += mult * q_scale;
            }
        }
        row[p_off + m_pos] = q_scale;
        a.push(row);
        b.push(0.0);
    }

    let raw_salvage_weight = RAW_SALVAGE_PROJECT_FRACTION * mean_proj;
    let mut c = vec![0.0; num_vars];
    let mut base_upkeep_debt_true = 0.0;

    for (pos, &s) in active_seats.iter().enumerate() {
        let m = usize::from(table.seats[s].upkeep_good);
        let mult = if s == m {
            1.0
        } else {
            1.0 + eff[m].refined_tariff
        };
        let upkeep_unit_penalty = eff[m].project_value * mult * SHAPLEY_UPKEEP_PENALTY_MULT;
        c[f_off + pos] = upkeep_unit_penalty * q_scale;
        base_upkeep_debt_true += upkeep_unit_penalty * table.seats[s].upkeep_amount;
        c[p_off + pos] = eff[s].project_value * q_scale;
        c[r_off + pos] = raw_salvage_weight * (1.0 - eff[s].decay_rate) * q_scale;
    }

    match solve_lp(&a, &b, &c).map_err(|e| FeasibilityError::SolverFailure(e.0))? {
        LpStatus::Optimal(sol) => Ok(sol.objective - base_upkeep_debt_true),
        LpStatus::Infeasible | LpStatus::Unbounded => Err(FeasibilityError::SolverFailure(
            "coalition equity LP failed to solve cleanly".to_owned(),
        )),
    }
}

/// Characteristic magnitude of every physical "amount" quantity in the table (`raw_yield_per_turn`,
/// `upkeep_amount`, and every converter `inputs`/`output_amount`), used *only* to rescale the
/// "quantity-type" free variables each LP below introduces (net refined surplus, raw salvage,
/// per-seat satisfied amount) via an exact column substitution `v_true = q_scale * v_internal` —
/// see the doc comments on [`solve_grand_surplus`] and [`coalition_upkeep_coverage`] for the full
/// rationale (`#46`). Deliberately pinned at exactly `1.0` (a complete no-op) whenever every
/// physical amount already lies in `[1e-3, 1e6]`, so nominal-scale behaviour is unchanged from
/// before `#46` (this was also the only range ever exercised by a pre-`#46` test, since the old,
/// narrower estimate — `raw_yield_per_turn`/`upkeep_amount` only — was already pinned at `1.0`
/// there too).
fn quantity_scale(table: &RingTable) -> f64 {
    let mut max_qty = 0.0_f64;
    for seat in &table.seats {
        max_qty = max_qty.max(seat.raw_yield_per_turn).max(seat.upkeep_amount);
        for conv in &seat.converters {
            max_qty = max_qty.max(conv.output_amount);
            for &(_, amt) in &conv.inputs {
                if amt > 0.0 {
                    max_qty = max_qty.max(amt);
                }
            }
        }
    }
    if max_qty > 0.0 && !(1e-3..=1e6).contains(&max_qty) {
        max_qty
    } else {
        1.0
    }
}

/// Shock-amortized-season counterpart of [`quantity_scale`] (`eff[k].raw_yield` in place of
/// `seat.raw_yield_per_turn`; converter `inputs`/`output_amount` are unaffected by horizon shocks
/// so are read directly from `table`).
fn eff_quantity_scale(table: &RingTable, eff: &[EffectiveSeatParams]) -> f64 {
    let mut max_qty = 0.0_f64;
    for (seat, eff_seat) in table.seats.iter().zip(eff.iter()) {
        max_qty = max_qty.max(eff_seat.raw_yield).max(seat.upkeep_amount);
        for conv in &seat.converters {
            max_qty = max_qty.max(conv.output_amount);
            for &(_, amt) in &conv.inputs {
                if amt > 0.0 {
                    max_qty = max_qty.max(amt);
                }
            }
        }
    }
    if max_qty > 0.0 && !(1e-3..=1e6).contains(&max_qty) {
        max_qty
    } else {
        1.0
    }
}

/// Converter run-count capacity bound, in true (unscaled) run-count units. `max_runs_per_turn` is
/// a dimensionless count, never a restated commodity amount, so — unlike the "quantity-type" free
/// variables handled via [`quantity_scale`] — it is never rescaled by any unit restatement and the
/// LP's converter-run variable itself (`x_c`) is always literally the true run count (`#46`).
fn effective_scaled_cap(_table: &RingTable, conv: &ConverterSpec, _q_scale: f64) -> f64 {
    conv.max_runs_per_turn
}

/// Shock-amortized-season counterpart of [`effective_scaled_cap`] (shocks never affect
/// `max_runs_per_turn`, so this is identical to it; kept as a separate function so every LP
/// builder below can call the "with_eff" variant uniformly).
fn effective_scaled_cap_with_eff(
    _table: &RingTable,
    _eff: &[EffectiveSeatParams],
    conv: &ConverterSpec,
    _q_scale: f64,
) -> f64 {
    conv.max_runs_per_turn
}

fn flatten_converters(table: &RingTable) -> Vec<&ConverterSpec> {
    table
        .seats
        .iter()
        .flat_map(|s| s.converters.iter())
        .collect()
}

fn validate_index_bounds(table: &RingTable) -> Result<usize, FeasibilityError> {
    let n = table.seat_count.as_usize();
    if table.seats.len() != n {
        return Err(FeasibilityError::InvalidTable(format!(
            "expected {n} seats, got {}",
            table.seats.len()
        )));
    }
    for (idx, seat) in table.seats.iter().enumerate() {
        if usize::from(seat.upkeep_good) >= n {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {idx} upkeep_good {} out of range 0..{n}",
                seat.upkeep_good
            )));
        }
        for conv in &seat.converters {
            if usize::from(conv.owner) >= n || usize::from(conv.output_good) >= n {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {idx} converter owner/output_good out of range 0..{n}"
                )));
            }
            for &(raw_g, _) in &conv.inputs {
                if usize::from(raw_g) >= n {
                    return Err(FeasibilityError::InvalidTable(format!(
                        "seat {idx} converter input raw_g {raw_g} out of range 0..{n}"
                    )));
                }
            }
        }
    }
    Ok(n)
}

fn validate_config_and_table(
    table: &RingTable,
    config: &GeneratorConfig,
) -> Result<Vec<ConverterMarginDiag>, FeasibilityError> {
    if !config.ev_tolerance.is_finite() || config.ev_tolerance <= 0.0 || config.ev_tolerance >= 1.0
    {
        return Err(FeasibilityError::InvalidTable(
            "ev_tolerance must lie in (0.0, 1.0)".to_owned(),
        ));
    }
    if !config.min_surplus_ratio.is_finite() || config.min_surplus_ratio <= 0.0 {
        return Err(FeasibilityError::InvalidTable(
            "min_surplus_ratio must be strictly positive".to_owned(),
        ));
    }
    if let Some(cap) = config.max_pair_share_cap
        && (!cap.is_finite() || cap <= 0.0 || cap > 1.0)
    {
        return Err(FeasibilityError::InvalidTable(
            "max_pair_share_cap must lie in (0.0, 1.0]".to_owned(),
        ));
    }

    let n = table.seat_count.as_usize();
    if table.seats.len() != n {
        return Err(FeasibilityError::InvalidTable(format!(
            "seat vector length {} does not match seat_count {n}",
            table.seats.len()
        )));
    }
    if table.numeraire_code != NUMERAIRE_CODE {
        return Err(FeasibilityError::InvalidTable(format!(
            "numeraire_code must be fixed {NUMERAIRE_CODE:?}, got {:?}",
            table.numeraire_code
        )));
    }
    if table.season_turn_window.0 < 24
        || table.season_turn_window.1 < table.season_turn_window.0
        || table.season_turn_window.1 == u8::MAX
    {
        return Err(FeasibilityError::InvalidTable(
            "invalid season_turn_window bounds".to_owned(),
        ));
    }

    let mut used_codes = HashSet::new();
    for (idx, seat) in table.seats.iter().enumerate() {
        if usize::from(seat.seat) != idx {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat index mismatch at slot {idx}: found {}",
                seat.seat
            )));
        }
        if usize::from(seat.raw_good) != idx || usize::from(seat.refined_good) != idx {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {idx} good indices must match seat index"
            )));
        }
        let expected_upkeep_good = ((idx + n - 1) % n) as u8;
        if seat.upkeep_good != expected_upkeep_good {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {idx} upkeep_good must be chiral predecessor {expected_upkeep_good}, got {}",
                seat.upkeep_good
            )));
        }
        if !used_codes.insert(seat.raw_code) || !used_codes.insert(seat.refined_code) {
            return Err(FeasibilityError::InvalidTable(
                "commodity currency codes must be pairwise distinct".to_owned(),
            ));
        }
        for (label, val) in [
            ("raw_yield_per_turn", seat.raw_yield_per_turn),
            ("refined_project_value", seat.refined_project_value),
            ("upkeep_amount", seat.upkeep_amount),
        ] {
            if !val.is_finite() || val <= 0.0 {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {idx} {label} must be finite and positive"
                )));
            }
        }
        for tariff in [seat.raw_export_tariff, seat.refined_export_tariff] {
            if !tariff.is_finite() || !(0.0..=0.35).contains(&tariff) {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {idx} export tariff {tariff} out of [0.0, 0.35]"
                )));
            }
        }
        if !seat.perishable_decay_rate.is_finite()
            || !(0.0..1.0).contains(&seat.perishable_decay_rate)
        {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {idx} perishable_decay_rate out of [0.0, 1.0)"
            )));
        }
        if seat.converters.is_empty() {
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {idx} must have at least one converter"
            )));
        }
        for conv in &seat.converters {
            if usize::from(conv.owner) != idx || usize::from(conv.output_good) != idx {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {idx} converter owner/output_good must belong to seat {idx}"
                )));
            }
            if conv.inputs.len() < 2
                || !conv.output_amount.is_finite()
                || conv.output_amount <= 0.0
                || !conv.max_runs_per_turn.is_finite()
                || conv.max_runs_per_turn <= 0.0
            {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {idx} converter has invalid stoichiometry or capacity"
                )));
            }
            let mut seen_inputs = HashSet::new();
            for &(raw_g, amt) in &conv.inputs {
                if usize::from(raw_g) >= n
                    || !amt.is_finite()
                    || amt <= 0.0
                    || !seen_inputs.insert(raw_g)
                {
                    return Err(FeasibilityError::InvalidTable(format!(
                        "seat {idx} converter input ({raw_g}, {amt}) is invalid"
                    )));
                }
            }
        }
    }

    for shock in &table.shocks {
        if usize::from(shock.target_seat) >= n
            || shock.hint_turn.checked_add(1) != Some(shock.forecast_turn)
            || shock.forecast_turn.checked_add(1) != Some(shock.realize_turn)
            || shock.realize_turn > table.season_turn_window.1
            || !shock.magnitude.is_finite()
            || !(0.0..=1.0).contains(&shock.magnitude)
            || shock.magnitude <= 0.0
        {
            return Err(FeasibilityError::InvalidTable(
                "invalid horizon shock schedule entry".to_owned(),
            ));
        }
    }

    // B2.2: validate Syndicate Projects (`1..=N` + `100` Concordat with all `N` refined goods).
    if table.projects.is_empty() {
        return Err(FeasibilityError::InvalidTable(
            "table must define Syndicate Projects".to_owned(),
        ));
    }
    let mut project_ids = HashSet::new();
    let mut has_concordat = false;
    for proj in &table.projects {
        if !project_ids.insert(proj.id) {
            return Err(FeasibilityError::InvalidTable(format!(
                "duplicate project id {}",
                proj.id
            )));
        }
        if proj.required_inputs.is_empty()
            || !proj.output_project_equity.is_finite()
            || proj.output_project_equity <= 0.0
        {
            return Err(FeasibilityError::InvalidTable(format!(
                "project {} has invalid inputs or equity reward",
                proj.id
            )));
        }
        let mut proj_goods = HashSet::new();
        for &(g, code, qty) in &proj.required_inputs {
            let g_idx = usize::from(g);
            if g_idx >= n
                || code != table.seats[g_idx].refined_code
                || !qty.is_finite()
                || qty <= 0.0
                || !proj_goods.insert(g)
            {
                return Err(FeasibilityError::InvalidTable(format!(
                    "project {} has invalid input ({g}, {code}, {qty})",
                    proj.id
                )));
            }
        }
        if proj.id == PROJECT_CONCORDAT_ID {
            has_concordat = true;
            if proj_goods.len() != n {
                return Err(FeasibilityError::InvalidTable(format!(
                    "project {PROJECT_CONCORDAT_ID} must require all {n} distinct refined goods, found {}",
                    proj_goods.len()
                )));
            }
        }
    }
    if !has_concordat {
        return Err(FeasibilityError::InvalidTable(format!(
            "table missing full-ring Concordat project {PROJECT_CONCORDAT_ID}"
        )));
    }

    // B2.2 + B1.2 + T5/A7: validate public graded Charter Mandate deck.
    if table.mandate_deck.len() < n {
        return Err(FeasibilityError::InvalidTable(format!(
            "mandate_deck length {} must be at least seat_count {n}",
            table.mandate_deck.len()
        )));
    }
    let mut card_ids = HashSet::new();
    for card in &table.mandate_deck {
        if !card_ids.insert(card.card_id) {
            return Err(FeasibilityError::InvalidTable(format!(
                "duplicate mandate card_id {}",
                card.card_id
            )));
        }
        card.kind.validate_for_seat_count(table.seat_count)?;
        if card.difficulty_completion_bps > BPS_SCALE {
            return Err(FeasibilityError::InvalidTable(format!(
                "mandate card {} completion bps {} exceeds {BPS_SCALE}",
                card.card_id, card.difficulty_completion_bps
            )));
        }
        if !card.bonus_vp.is_finite()
            || !(MIN_MANDATE_BONUS_VP..=MAX_MANDATE_BONUS_VP).contains(&card.bonus_vp)
        {
            return Err(FeasibilityError::InvalidTable(format!(
                "mandate card {} bonus_vp {} outside {MIN_MANDATE_BONUS_VP}..={MAX_MANDATE_BONUS_VP}",
                card.card_id, card.bonus_vp
            )));
        }
        let expected_vp = bonus_vp_for_completion_bps(card.difficulty_completion_bps);
        if (card.bonus_vp - expected_vp).abs() > 1e-6 {
            return Err(FeasibilityError::InvalidTable(format!(
                "mandate card {} bonus_vp {} mismatches graded scale {expected_vp}",
                card.card_id, card.bonus_vp
            )));
        }
    }

    // B2.1: per-converter positive clearing-price value-added check. The floor is relative to
    // each converter's own characteristic trade value (`margin_scale`) rather than a fixed
    // absolute epsilon, so the check stays invariant when every amount/price is restated at an
    // extreme unit scale (`#46`).
    let converter_margins = compute_converter_clearing_margins(table)?;
    for diag in &converter_margins {
        let margin_floor = CONVERTER_MARGIN_REL_TOL * diag.margin_scale.max(f64::MIN_POSITIVE);
        if !diag.baseline_clearing_margin.is_finite()
            || !diag.season_clearing_margin.is_finite()
            || diag.baseline_clearing_margin <= margin_floor
            || diag.season_clearing_margin <= margin_floor
        {
            if diag.is_secondary {
                return Err(FeasibilityError::InvalidTable(format!(
                    "seat {} converter {} failed B2.1 value-added check: secondary converter multipliers push clearing value-added margin below zero (baseline={:.4}, season={:.4})",
                    diag.owner,
                    diag.converter_index,
                    diag.baseline_clearing_margin,
                    diag.season_clearing_margin
                )));
            }
            return Err(FeasibilityError::InvalidTable(format!(
                "seat {} converter {} failed B2.1 positive clearing value-added check (baseline={:.4}, season={:.4})",
                diag.owner,
                diag.converter_index,
                diag.baseline_clearing_margin,
                diag.season_clearing_margin
            )));
        }
    }

    Ok(converter_margins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        ALLOWED_COMMODITY_GLOSSARY, CurrencyCode, GENERATOR_VERSION, HorizonShockKind,
        MandateObjective, ScheduledShock, SeatCount, SeatSpec, default_mandate_deck_for_table,
        default_projects_for_seats,
    };

    fn make_symmetric_table(seat_count: SeatCount) -> RingTable {
        let n = seat_count.as_usize();
        let mut seats = Vec::with_capacity(n);
        for i in 0..n {
            let r_code = CurrencyCode::from_bytes(ALLOWED_COMMODITY_GLOSSARY[2 * i].0);
            let m_code = CurrencyCode::from_bytes(ALLOWED_COMMODITY_GLOSSARY[2 * i + 1].0);
            let (Ok(raw_code), Ok(refined_code)) = (r_code, m_code) else {
                panic!("valid allow-listed commodity code");
            };
            seats.push(SeatSpec {
                seat: i as u8,
                raw_good: i as u8,
                raw_code,
                raw_yield_per_turn: 10.0,
                refined_good: i as u8,
                refined_code,
                refined_project_value: 2.0,
                upkeep_good: ((i + n - 1) % n) as u8,
                upkeep_amount: 2.0,
                raw_export_tariff: 0.10,
                refined_export_tariff: 0.10,
                perishable_decay_rate: 0.20,
                converters: vec![ConverterSpec {
                    owner: i as u8,
                    inputs: vec![(((i + 1) % n) as u8, 1.7), (((i + 2) % n) as u8, 2.3)],
                    output_good: i as u8,
                    output_amount: 3.2,
                    max_runs_per_turn: 4.0,
                    is_secondary: false,
                }],
            });
        }
        let projects = default_projects_for_seats(&seats);
        let mandate_deck = default_mandate_deck_for_table(seat_count, &seats);
        RingTable {
            generator_version: GENERATOR_VERSION.to_owned(),
            config: GeneratorConfig::default(),
            seed: 1,
            attempt: 0,
            seat_count,
            numeraire_code: NUMERAIRE_CODE.to_owned(),
            season_turn_window: (24, 28),
            seats,
            projects,
            mandate_deck,
            shocks: Vec::new(),
        }
    }

    #[test]
    fn symmetric_ring_tables_satisfy_all_three_invariants_under_both_ev_methods() {
        for ev_method in [EvMethod::ShadowPrice, EvMethod::Shapley] {
            let cfg = GeneratorConfig {
                ev_method,
                ..GeneratorConfig::default()
            };
            for sc in SeatCount::ALL {
                let mut table = make_symmetric_table(sc);
                table.config = cfg.clone();
                let Ok(report) = check_feasibility(&table) else {
                    panic!("symmetric table for {sc:?} / {ev_method:?} must be feasible");
                };
                assert_eq!(report.ev_method, ev_method);
                assert!(report.max_1seat_upkeep_coverage < 1e-9);
                assert!(report.max_2seat_upkeep_coverage < 1e-9);
                assert!((report.max_3seat_upkeep_coverage - (1.0 / 3.0)).abs() < 1e-6);
                if sc.as_usize() >= 5 {
                    assert!((report.max_4seat_upkeep_coverage.unwrap_or(0.0) - 0.5).abs() < 1e-6);
                }
                assert!(report.surplus_to_upkeep_ratio >= cfg.min_surplus_ratio);
                assert!(report.max_relative_ev_deviation < 1e-9);

                if ev_method == EvMethod::ShadowPrice {
                    let sum_evs: f64 = report.seat_expected_values.iter().sum();
                    assert!(
                        (sum_evs - report.season_effective_net_surplus).abs() < 1e-10,
                        "shadow-price EVs must conserve shadow LP objective: {sum_evs} vs {}",
                        report.season_effective_net_surplus
                    );
                    assert!(
                        (sum_evs - report.net_converter_surplus).abs() < 1e-5,
                        "on shock-free table shadow LP agrees with baseline net surplus: {sum_evs} vs {}",
                        report.net_converter_surplus
                    );
                }
            }
        }
    }

    #[test]
    fn symmetric_equal_input_even_ring_resolves_degenerate_dual_symmetrically() {
        let mut table = make_symmetric_table(SeatCount::Four);
        for (i, seat) in table.seats.iter_mut().enumerate().take(4) {
            seat.converters[0].inputs =
                vec![(((i + 1) % 4) as u8, 2.0), (((i + 2) % 4) as u8, 2.0)];
        }
        let Ok(report) = check_feasibility(&table) else {
            panic!("degenerate symmetric N=4 ring must balance dual face symmetrically");
        };
        assert!(report.max_relative_ev_deviation < 1e-9);
    }

    #[test]
    fn negative_controls_reject_each_invariant_and_edge_cases() {
        // 0. Non-CRED numeraire rejected.
        let mut t0 = make_symmetric_table(SeatCount::Four);
        t0.numeraire_code = "XRP".to_owned();
        assert!(matches!(
            check_feasibility(&t0),
            Err(FeasibilityError::InvalidTable(_))
        ));

        // 1a. Pair covers upkeep when converter uses own raw + adjacent raw.
        let mut t1 = make_symmetric_table(SeatCount::Five);
        t1.seats[0].converters[0].inputs = vec![(0, 2.0), (1, 2.0)];
        assert!(matches!(
            check_feasibility(&t1),
            Err(FeasibilityError::PairCoversUpkeep { pair: (0, 1), .. })
        ));

        // 1b. Tiny-capacity secondary autarkic converter (positive margin, < 1e-7 LP coverage) still rejected structurally (C3).
        let mut t_tiny = make_symmetric_table(SeatCount::Five);
        t_tiny.seats[0].converters.push(ConverterSpec {
            owner: 0,
            inputs: vec![(1, 1.0), (0, 1.0)],
            output_good: 0,
            output_amount: 3.2,
            max_runs_per_turn: 1e-9,
            is_secondary: true,
        });
        assert!(matches!(
            check_feasibility(&t_tiny),
            Err(FeasibilityError::PairCoversUpkeep { pair: (0, 1), .. })
        ));

        // 2. Insufficient surplus when raw yields are too low to pay upkeep.
        let mut t2 = make_symmetric_table(SeatCount::Five);
        for s in &mut t2.seats {
            s.raw_yield_per_turn = 1.0;
        }
        assert!(matches!(
            check_feasibility(&t2),
            Err(FeasibilityError::InsufficientSurplus { .. })
        ));

        // 3. Seat EV imbalance when one seat gets a huge yield boost (both EV methods).
        for ev_method in [EvMethod::ShadowPrice, EvMethod::Shapley] {
            let mut t3 = make_symmetric_table(SeatCount::Five);
            t3.seats[0].raw_yield_per_turn = 25.0;
            t3.config.ev_method = ev_method;
            assert!(matches!(
                check_feasibility(&t3),
                Err(FeasibilityError::SeatEvOutOfTolerance { .. })
            ));
        }

        // 4. Dimensionless unit scale invariance (`0.1`, `0.01`, `10.0` in both run-cap and per-run-amount forms, B-1).
        for scale in [0.1_f64, 0.01, 10.0] {
            let mut t_scaled = make_symmetric_table(SeatCount::Five);
            for s in &mut t_scaled.seats {
                s.raw_yield_per_turn *= scale;
                s.upkeep_amount *= scale;
                for c in &mut s.converters {
                    c.max_runs_per_turn *= scale;
                }
            }
            for p in &mut t_scaled.projects {
                for input in &mut p.required_inputs {
                    input.2 *= scale;
                }
                p.output_project_equity *= scale;
            }
            for card in &mut t_scaled.mandate_deck {
                match &mut card.kind {
                    MandateObjective::MinProjectEquity { target } => *target *= scale,
                    MandateObjective::MinRefinedVariety { min_each, .. } => *min_each *= scale,
                    MandateObjective::MaintainCleanCredit { .. }
                    | MandateObjective::MinActivePartners { .. } => {}
                }
            }
            assert!(
                check_feasibility(&t_scaled).is_ok(),
                "symmetric table failed run-scaled unit invariance at scale={scale}"
            );
            t_scaled.config.ev_method = EvMethod::Shapley;
            assert!(
                check_feasibility(&t_scaled).is_ok(),
                "symmetric Shapley table failed run-scaled unit invariance at scale={scale}"
            );

            let mut t_per_run = make_symmetric_table(SeatCount::Five);
            for s in &mut t_per_run.seats {
                s.raw_yield_per_turn *= scale;
                s.upkeep_amount *= scale;
                for c in &mut s.converters {
                    for input in &mut c.inputs {
                        input.1 *= scale;
                    }
                    c.output_amount *= scale;
                }
            }
            for p in &mut t_per_run.projects {
                for input in &mut p.required_inputs {
                    input.2 *= scale;
                }
                p.output_project_equity *= scale;
            }
            for card in &mut t_per_run.mandate_deck {
                match &mut card.kind {
                    MandateObjective::MinProjectEquity { target } => *target *= scale,
                    MandateObjective::MinRefinedVariety { min_each, .. } => *min_each *= scale,
                    MandateObjective::MaintainCleanCredit { .. }
                    | MandateObjective::MinActivePartners { .. } => {}
                }
            }
            assert!(
                check_feasibility(&t_per_run).is_ok(),
                "symmetric table failed per-run-amount unit invariance at scale={scale}"
            );
            t_per_run.config.ev_method = EvMethod::Shapley;
            assert!(
                check_feasibility(&t_per_run).is_ok(),
                "symmetric Shapley table failed per-run-amount unit invariance at scale={scale}"
            );
        }

        // 5. Public coalition_upkeep_coverage validates malformed indices instead of panicking (C5).
        let mut t_bad = make_symmetric_table(SeatCount::Four);
        t_bad.seats[0].converters[0].owner = 99;
        assert!(matches!(
            coalition_upkeep_coverage(&t_bad, &[0, 1]),
            Err(FeasibilityError::InvalidTable(_))
        ));
    }

    #[test]
    fn b21_per_converter_clearing_margin_rejects_negative_value_added_with_secondary_diagnostic() {
        let mut table = make_symmetric_table(SeatCount::Five);
        table.seats[0].converters.push(ConverterSpec {
            owner: 0,
            inputs: vec![(2, 6.0), (3, 7.0)],
            output_good: 0,
            output_amount: 1.0,
            max_runs_per_turn: 2.0,
            is_secondary: true,
        });
        let Err(err) = check_feasibility(&table) else {
            panic!("negative-margin secondary must fail");
        };
        match err {
            FeasibilityError::InvalidTable(msg) => {
                assert!(
                    msg.contains("secondary converter multipliers"),
                    "expected secondary diagnostic, got: {msg}"
                );
            }
            other => panic!("expected InvalidTable diagnostic, got: {other:?}"),
        }
    }

    #[test]
    fn b22_project_concordat_all_goods_and_b12_mandate_bounds_are_enforced() {
        let mut t_proj = make_symmetric_table(SeatCount::Five);
        let Some(concordat) = t_proj
            .projects
            .iter_mut()
            .find(|p| p.id == PROJECT_CONCORDAT_ID)
        else {
            panic!("symmetric table has concordat");
        };
        concordat.required_inputs.pop();
        assert!(matches!(
            check_feasibility(&t_proj),
            Err(FeasibilityError::InvalidTable(_))
        ));

        let mut t_mand = make_symmetric_table(SeatCount::Four);
        t_mand.mandate_deck[0].kind = MandateObjective::MinActivePartners { min_partners: 3 };
        assert!(matches!(
            check_feasibility(&t_mand),
            Err(FeasibilityError::InvalidTable(_))
        ));

        // 5. season_turn_window.1 == u8::MAX and degenerate/overflowing shock turns must be refused.
        let mut t_win_max = make_symmetric_table(SeatCount::Four);
        t_win_max.season_turn_window = (24, u8::MAX);
        assert!(matches!(
            check_feasibility(&t_win_max),
            Err(FeasibilityError::InvalidTable(_))
        ));

        let mut t_shock_sat = make_symmetric_table(SeatCount::Four);
        t_shock_sat.shocks.push(ScheduledShock {
            hint_turn: u8::MAX,
            forecast_turn: u8::MAX,
            realize_turn: u8::MAX,
            target_seat: 0,
            kind: HorizonShockKind::SupplyFreeze,
            magnitude: 0.25,
        });
        assert!(matches!(
            check_feasibility(&t_shock_sat),
            Err(FeasibilityError::InvalidTable(_))
        ));
    }

    #[test]
    fn ev_reference_pins_shadow_lp_objective_under_shocks_and_rejects_pair_share_cap_override() {
        let mut shocked = make_symmetric_table(SeatCount::Five);
        for s in 0..5 {
            shocked.shocks.push(ScheduledShock {
                hint_turn: 2 + (s as u8) * 3,
                forecast_turn: 3 + (s as u8) * 3,
                realize_turn: 4 + (s as u8) * 3,
                target_seat: s as u8,
                kind: HorizonShockKind::DemandSurge,
                magnitude: 0.25,
            });
        }
        let Ok(report) = check_feasibility(&shocked) else {
            panic!("uniform demand surge stays balanced");
        };
        let sum_evs: f64 = report.seat_expected_values.iter().sum();
        let rel_shadow = ((sum_evs - report.season_effective_net_surplus)
            / report.season_effective_net_surplus)
            .abs();
        assert!(
            rel_shadow < 1e-11,
            "shadow LP objective conservation failed: rel_gap={rel_shadow}"
        );
        assert!(
            (report.season_effective_net_surplus - report.net_converter_surplus).abs() > 1e-3,
            "shocked shadow LP reference differs measurably from Turn-1 unshocked baseline"
        );

        shocked.config.max_pair_share_cap = Some(0.05);
        assert!(matches!(
            check_feasibility(&shocked),
            Err(FeasibilityError::PairShareExceedsCap { .. })
        ));
    }

    #[test]
    fn loaded_table_failing_rollout_gate_is_refused_by_check_feasibility() {
        let cfg = GeneratorConfig {
            seat_count: Some(SeatCount::Five),
            ..GeneratorConfig::default()
        };
        let Ok((table, _)) = crate::generator::generate_ring_table(17, &cfg) else {
            panic!("seed 17 must generate cleanly");
        };
        let Ok(json) = serde_json::to_string(&table) else {
            panic!("table must serialize");
        };
        let Ok(mut loaded) = serde_json::from_str::<RingTable>(&json) else {
            panic!("table must deserialize");
        };
        let Some(concordat) = loaded
            .projects
            .iter_mut()
            .find(|p| p.id == PROJECT_CONCORDAT_ID)
        else {
            panic!("loaded table must carry Concordat project");
        };
        for input in &mut concordat.required_inputs {
            input.2 = 10_000.0;
        }
        let res = check_feasibility(&loaded);
        assert!(
            matches!(res, Err(FeasibilityError::RolloutGateFailed(_))),
            "expected RolloutGateFailed on loaded table, got {res:?}"
        );
    }

    fn structural_max_fed_in_bloc_size(table: &RingTable, k: usize) -> usize {
        let n = table.seat_count.as_usize();
        let mut max_fed = 0usize;
        for mask in 1usize..(1usize << n) {
            if mask.count_ones() as usize != k {
                continue;
            }
            let in_bloc = |idx: usize| (mask & (1usize << idx)) != 0;
            let active_convs: Vec<&ConverterSpec> = table
                .seats
                .iter()
                .flat_map(|s| s.converters.iter())
                .filter(|conv| {
                    in_bloc(usize::from(conv.owner))
                        && conv.output_amount > 0.0
                        && conv.max_runs_per_turn > 0.0
                        && conv
                            .inputs
                            .iter()
                            .all(|&(raw_g, amt)| amt <= 0.0 || in_bloc(usize::from(raw_g)))
                })
                .collect();
            let fed = (0..n)
                .filter(|&s| {
                    in_bloc(s)
                        && table.seats[s].upkeep_amount > 0.0
                        && active_convs
                            .iter()
                            .any(|c| c.output_good == table.seats[s].upkeep_good)
                })
                .count();
            max_fed = max_fed.max(fed);
        }
        max_fed
    }

    /// Per-bloc LP-weighted upkeep coverage bound (`docs/design-v2.md` §1.3): for EACH individual
    /// `k`-seat bloc `B`, `coalition_upkeep_coverage(table, B) <= (sum of the bloc's `top` largest
    /// per-seat upkeeps) / (sum of the bloc's total upkeep) + 1e-6`, where `top == 1` for 3-seat
    /// blocs and `top == 2` for 4-seat blocs. This is strictly tighter than comparing against the
    /// *global* largest-upkeep seat(s) across the whole table, which is too loose whenever the
    /// global max-upkeep seat(s) are not members of a given bloc.
    fn assert_per_bloc_upkeep_bound(
        table: &RingTable,
        n: usize,
        seed: u64,
        k: usize,
        top: usize,
    ) -> Result<f64, Box<dyn std::error::Error>> {
        let mut max_cov = 0.0_f64;
        for mask in 1usize..(1usize << n) {
            if mask.count_ones() as usize != k {
                continue;
            }
            let bloc: Vec<u8> = (0..n)
                .filter(|&i| (mask & (1usize << i)) != 0)
                .map(|i| i as u8)
                .collect();
            let cov = coalition_upkeep_coverage(table, &bloc)?;
            let mut bloc_upkeeps: Vec<f64> = bloc
                .iter()
                .map(|&s| table.seats[usize::from(s)].upkeep_amount)
                .collect();
            bloc_upkeeps.sort_by(f64::total_cmp);
            let bloc_sum: f64 = bloc_upkeeps.iter().sum();
            assert!(
                bloc_sum > 0.0,
                "N={n} seed={seed} bloc {bloc:?} had non-positive upkeep sum"
            );
            let top_sum: f64 = bloc_upkeeps[bloc_upkeeps.len() - top..].iter().sum();
            let bound = top_sum / bloc_sum;
            assert!(
                cov <= bound + 1e-6,
                "N={n} seed={seed} {k}-seat bloc {bloc:?} LP coverage {cov:.6} exceeded per-bloc bound {bound:.6} (top-{top}/{bloc_sum:.4})"
            );
            max_cov = max_cov.max(cov);
        }
        Ok(max_cov)
    }

    #[test]
    fn generated_tables_enforce_all_design_v2_bloc_bounds() -> Result<(), Box<dyn std::error::Error>>
    {
        for sc in SeatCount::ALL {
            let n = sc.as_usize();
            let cfg = GeneratorConfig {
                seat_count: Some(sc),
                ..GeneratorConfig::default()
            };
            let mut max_1_lp = 0.0_f64;
            let mut max_2_lp = 0.0_f64;
            let mut max_3_lp = 0.0_f64;
            let mut max_4_lp = 0.0_f64;
            let mut max_3_unw = 0usize;
            let mut max_4_unw = 0usize;

            for seed in 0u64..600 {
                let (table, report) = crate::generator::generate_ring_table(seed, &cfg)
                    .map_err(|e| format!("seed {seed} failed for {sc:?}: {e:?}"))?;
                let unw1 = structural_max_fed_in_bloc_size(&table, 1);
                let unw2 = structural_max_fed_in_bloc_size(&table, 2);
                let unw3 = structural_max_fed_in_bloc_size(&table, 3);
                assert_eq!(unw1, 0, "N={n} seed={seed} 1-seat unweighted fed > 0");
                assert_eq!(unw2, 0, "N={n} seed={seed} 2-seat unweighted fed > 0");
                assert!(
                    unw3 <= 1,
                    "N={n} seed={seed} 3-seat bloc fed {unw3} > 1 member"
                );
                assert!(report.max_1seat_upkeep_coverage <= 1e-7);
                assert!(report.max_2seat_upkeep_coverage <= 1e-7);

                // Tight per-bloc 3-seat bound: EACH 3-seat bloc `B` is bounded by its own single
                // largest member's upkeep share, not the table-wide largest upkeep seat.
                let bloc3_max = assert_per_bloc_upkeep_bound(&table, n, seed, 3, 1)?;
                assert!(
                    report.max_3seat_upkeep_coverage <= (1.0 / 3.0) + 0.006,
                    "N={n} seed={seed} 3-seat LP coverage {:.6} exceeded 1/3 + 0.006 bound",
                    report.max_3seat_upkeep_coverage
                );

                max_1_lp = max_1_lp.max(report.max_1seat_upkeep_coverage);
                max_2_lp = max_2_lp.max(report.max_2seat_upkeep_coverage);
                max_3_lp = max_3_lp.max(bloc3_max);
                max_3_unw = max_3_unw.max(unw3);

                if n >= 5 {
                    let unw4 = structural_max_fed_in_bloc_size(&table, 4);
                    max_4_unw = max_4_unw.max(unw4);
                    assert!(
                        unw4 <= 2,
                        "N={n} seed={seed} 4-seat bloc fed {unw4} > 2 members"
                    );

                    // Tight per-bloc 4-seat bound: EACH 4-seat bloc `B` is bounded by its own top-2
                    // members' combined upkeep share, not the table-wide top-2 upkeep seats.
                    let bloc4_max = assert_per_bloc_upkeep_bound(&table, n, seed, 4, 2)?;
                    max_4_lp = max_4_lp.max(bloc4_max);
                    assert!(
                        report.max_4seat_upkeep_coverage.unwrap_or(1.0) <= 0.5 + 0.005,
                        "N={n} seed={seed} 4-seat LP coverage {:?} exceeded 0.5 + 0.005 bound",
                        report.max_4seat_upkeep_coverage
                    );
                }
            }
            println!(
                "BLOC_BOUNDS N={n} (600 seeds): max_1_lp={max_1_lp:.6} max_2_lp={max_2_lp:.6} max_3_unw={max_3_unw}/3 max_3_lp={max_3_lp:.4} max_4_unw={max_4_unw}/4 max_4_lp={max_4_lp:.4}"
            );
        }
        Ok(())
    }

    #[test]
    fn rollout_gate_is_dimensionless_across_scales_and_per_run_amounts() {
        for sc in SeatCount::ALL {
            let cfg = GeneratorConfig {
                seat_count: Some(sc),
                ..GeneratorConfig::default()
            };
            for seed in 0u64..25 {
                let Ok((base_table, base_rep)) = crate::generator::generate_ring_table(seed, &cfg)
                else {
                    panic!("seed {seed} failed for {sc:?}");
                };
                let base_rollout = compute_rollout_grading(&base_table, &base_rep);

                for scale in [0.1_f64, 0.01, 10.0] {
                    // Form 1: restate all commodity/project/mandate quantities and converter run caps by `scale`.
                    let mut run_scaled = base_table.clone();
                    for s in &mut run_scaled.seats {
                        s.raw_yield_per_turn *= scale;
                        s.upkeep_amount *= scale;
                        for c in &mut s.converters {
                            c.max_runs_per_turn *= scale;
                        }
                    }
                    for p in &mut run_scaled.projects {
                        for input in &mut p.required_inputs {
                            input.2 *= scale;
                        }
                        p.output_project_equity *= scale;
                    }
                    for card in &mut run_scaled.mandate_deck {
                        match &mut card.kind {
                            MandateObjective::MinProjectEquity { target } => *target *= scale,
                            MandateObjective::MinRefinedVariety { min_each, .. } => {
                                *min_each *= scale;
                            }
                            MandateObjective::MaintainCleanCredit { .. }
                            | MandateObjective::MinActivePartners { .. } => {}
                        }
                    }
                    let rep_rs = match check_feasibility(&run_scaled) {
                        Ok(r) => r,
                        Err(err) => panic!(
                            "B-1 run-scaled table ({sc:?} seed={seed} scale={scale}) refused: {err}"
                        ),
                    };
                    let roll_rs = compute_rollout_grading(&run_scaled, &rep_rs);
                    assert_eq!(
                        roll_rs.per_card_completion_bps, base_rollout.per_card_completion_bps,
                        "run-scaled mandate completions changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_rs.total_project_batches, base_rollout.total_project_batches,
                        "run-scaled project batches changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_rs.concordat_batches, base_rollout.concordat_batches,
                        "run-scaled concordat batches changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_rs.distinct_refined_goods_produced,
                        base_rollout.distinct_refined_goods_produced
                    );
                    assert!(
                        (roll_rs.rollout_trade_concentration.max_pair_share
                            - base_rollout.rollout_trade_concentration.max_pair_share)
                            .abs()
                            < 1e-11
                    );

                    // Form 2: restate via per-run amounts (`inputs` and `output_amount` scaled, `max_runs_per_turn` held constant).
                    let mut amt_scaled = base_table.clone();
                    for s in &mut amt_scaled.seats {
                        s.raw_yield_per_turn *= scale;
                        s.upkeep_amount *= scale;
                        for c in &mut s.converters {
                            for input in &mut c.inputs {
                                input.1 *= scale;
                            }
                            c.output_amount *= scale;
                        }
                    }
                    for p in &mut amt_scaled.projects {
                        for input in &mut p.required_inputs {
                            input.2 *= scale;
                        }
                        p.output_project_equity *= scale;
                    }
                    for card in &mut amt_scaled.mandate_deck {
                        match &mut card.kind {
                            MandateObjective::MinProjectEquity { target } => *target *= scale,
                            MandateObjective::MinRefinedVariety { min_each, .. } => {
                                *min_each *= scale;
                            }
                            MandateObjective::MaintainCleanCredit { .. }
                            | MandateObjective::MinActivePartners { .. } => {}
                        }
                    }
                    let rep_as = match check_feasibility(&amt_scaled) {
                        Ok(r) => r,
                        Err(err) => panic!(
                            "B-1 per-run-amount scaled table ({sc:?} seed={seed} scale={scale}) refused: {err}"
                        ),
                    };
                    let roll_as = compute_rollout_grading(&amt_scaled, &rep_as);
                    assert_eq!(
                        roll_as.per_card_completion_bps, base_rollout.per_card_completion_bps,
                        "per-run-amount mandate completions changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_as.total_project_batches, base_rollout.total_project_batches,
                        "per-run-amount project batches changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_as.concordat_batches, base_rollout.concordat_batches,
                        "per-run-amount concordat batches changed at {sc:?} seed={seed} scale={scale}"
                    );
                    assert_eq!(
                        roll_as.distinct_refined_goods_produced,
                        base_rollout.distinct_refined_goods_produced
                    );
                    assert!(
                        (roll_as.rollout_trade_concentration.max_pair_share
                            - base_rollout.rollout_trade_concentration.max_pair_share)
                            .abs()
                            < 1e-11
                    );
                }
            }
        }
    }

    /// Restates `table` in per-amount unit-scale form at factor `scale`: `raw_yield_per_turn`,
    /// `upkeep_amount`, every converter `inputs`/`output_amount`, and every project/mandate
    /// quantity are multiplied by `scale`; `max_runs_per_turn` and every price/tariff/decay-rate
    /// are left untouched (`#46` "Form 2").
    fn restate_per_amount_unit_scale(table: &RingTable, scale: f64) -> RingTable {
        let mut t = table.clone();
        for s in &mut t.seats {
            s.raw_yield_per_turn *= scale;
            s.upkeep_amount *= scale;
            for c in &mut s.converters {
                for input in &mut c.inputs {
                    input.1 *= scale;
                }
                c.output_amount *= scale;
            }
        }
        for p in &mut t.projects {
            for input in &mut p.required_inputs {
                input.2 *= scale;
            }
            p.output_project_equity *= scale;
        }
        for card in &mut t.mandate_deck {
            match &mut card.kind {
                MandateObjective::MinProjectEquity { target } => *target *= scale,
                MandateObjective::MinRefinedVariety { min_each, .. } => *min_each *= scale,
                MandateObjective::MaintainCleanCredit { .. }
                | MandateObjective::MinActivePartners { .. } => {}
            }
        }
        t
    }

    /// `#46`: pins that restating a feasible [`RingTable`] in per-amount unit-scale form across
    /// both extremes named in the issue (solver failures at `1e5x`+, invalid tables at `1e-12x`
    /// and below) — plus `1e-6x`, `1e6x`, and `1e9x` — preserves the feasibility verdict, the
    /// surplus-to-upkeep ratio, the full rollout grading, every seat's *relative* expected-value
    /// share, and the Shapley relative-deviation guard identically against the unscaled `1x`
    /// baseline, across `N = 4, 5, 6`.
    ///
    /// Two epsilons are used: [`EPS_PRIMAL`] (tight) for the surplus ratio and rollout grading,
    /// which are derived purely from the LP's primal optimum and so are exactly scale-invariant
    /// up to ordinary floating-point rounding; and [`EPS_EV`] (looser) for the seat EV shares and
    /// Shapley deviation, which are derived from the shadow LP's *dual*. On a primal-degenerate
    /// table (ties for the optimal basis — already exercised at nominal scale by
    /// `symmetric_equal_input_even_ring_resolves_degenerate_dual_symmetrically`), multiple
    /// optimal dual vectors exist and [`select_balanced_optimal_dual`]'s own secondary LP (with
    /// its own floating-point-scale-sensitive tie-break) can land on a measurably different point
    /// within that optimal face at a different unit scale while remaining fully KKT-optimal.
    #[test]
    fn b1_per_amount_unit_scale_invariance_holds_at_extreme_scales()
    -> Result<(), Box<dyn std::error::Error>> {
        const EXTREME_SCALES: [f64; 5] = [1e-12, 1e-6, 1e5, 1e6, 1e9];
        const EPS_PRIMAL: f64 = 1e-6;
        const EPS_EV: f64 = 1e-3;

        for sc in [SeatCount::Four, SeatCount::Five, SeatCount::Six] {
            let cfg = GeneratorConfig {
                seat_count: Some(sc),
                ..GeneratorConfig::default()
            };
            for seed in 0u64..20 {
                let (base_table, base_report) = crate::generator::generate_ring_table(seed, &cfg)?;
                let base_rollout = compute_rollout_grading(&base_table, &base_report);
                assert!(
                    base_report.mean_seat_ev.is_finite() && base_report.mean_seat_ev > 0.0,
                    "{sc:?} seed={seed}: baseline mean seat EV must be positive"
                );
                let base_shares: Vec<f64> = base_report
                    .seat_expected_values
                    .iter()
                    .map(|&ev| ev / base_report.mean_seat_ev)
                    .collect();

                let shapley_cfg = GeneratorConfig {
                    seat_count: Some(sc),
                    ev_method: EvMethod::Shapley,
                    ..GeneratorConfig::default()
                };
                let (base_shapley_table, base_shapley_report) =
                    crate::generator::generate_ring_table(seed, &shapley_cfg)?;

                for &scale in &EXTREME_SCALES {
                    let t = restate_per_amount_unit_scale(&base_table, scale);
                    let report = check_feasibility(&t)?;

                    let ratio_gap = (report.surplus_to_upkeep_ratio
                        - base_report.surplus_to_upkeep_ratio)
                        .abs();
                    assert!(
                        ratio_gap < EPS_PRIMAL,
                        "surplus_to_upkeep_ratio drifted at scale={scale:e} {sc:?} seed={seed}: {} vs baseline {} (gap {ratio_gap})",
                        report.surplus_to_upkeep_ratio,
                        base_report.surplus_to_upkeep_ratio
                    );

                    assert!(
                        report.mean_seat_ev.is_finite() && report.mean_seat_ev > 0.0,
                        "scale={scale:e} {sc:?} seed={seed}: scaled mean seat EV must be positive"
                    );
                    for (i, (&ev, &base_share)) in report
                        .seat_expected_values
                        .iter()
                        .zip(base_shares.iter())
                        .enumerate()
                    {
                        let share = ev / report.mean_seat_ev;
                        let share_gap = (share - base_share).abs();
                        assert!(
                            share_gap < EPS_EV,
                            "seat {i} EV share drifted at scale={scale:e} {sc:?} seed={seed}: {share} vs baseline {base_share} (gap {share_gap})"
                        );
                    }

                    let dev_gap = (report.max_relative_ev_deviation
                        - base_report.max_relative_ev_deviation)
                        .abs();
                    assert!(
                        dev_gap < EPS_EV,
                        "max_relative_ev_deviation drifted at scale={scale:e} {sc:?} seed={seed}: {} vs baseline {} (gap {dev_gap})",
                        report.max_relative_ev_deviation,
                        base_report.max_relative_ev_deviation
                    );

                    let rollout = compute_rollout_grading(&t, &report);
                    assert_eq!(
                        rollout.per_card_completion_bps,
                        base_rollout.per_card_completion_bps
                    );
                    assert_eq!(
                        rollout.total_project_batches,
                        base_rollout.total_project_batches
                    );
                    assert_eq!(rollout.concordat_batches, base_rollout.concordat_batches);
                    assert_eq!(
                        rollout.distinct_refined_goods_produced,
                        base_rollout.distinct_refined_goods_produced
                    );
                    let pair_share_gap = (rollout.rollout_trade_concentration.max_pair_share
                        - base_rollout.rollout_trade_concentration.max_pair_share)
                        .abs();
                    assert!(
                        pair_share_gap < EPS_PRIMAL,
                        "rollout trade concentration drifted at scale={scale:e} {sc:?} seed={seed} (gap {pair_share_gap})"
                    );

                    let shapley_t = restate_per_amount_unit_scale(&base_shapley_table, scale);
                    let shapley_report = check_feasibility(&shapley_t)?;
                    let shapley_dev_gap = (shapley_report.max_relative_ev_deviation
                        - base_shapley_report.max_relative_ev_deviation)
                        .abs();
                    assert!(
                        shapley_dev_gap < EPS_EV,
                        "Shapley max_relative_ev_deviation drifted at scale={scale:e} {sc:?} seed={seed}: {} vs baseline {} (gap {shapley_dev_gap})",
                        shapley_report.max_relative_ev_deviation,
                        base_shapley_report.max_relative_ev_deviation
                    );
                }
            }
        }
        Ok(())
    }
}
