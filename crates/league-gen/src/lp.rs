//! Self-certifying Two-Phase Simplex LP solver with Bland's anti-cycling rule.
//!
//! Solves standard inequality form:
//! `maximize c^T x` subject to `A x <= b, x >= 0`.
//! Every optimal solution is verified against primal feasibility, dual
//! feasibility, and strong duality (`|c^T x - b^T y| <= tol`) before returning.

use std::fmt;

const PIVOT_TOL: f64 = 1e-10;
const FEAS_TOL: f64 = 1e-6;
const DUAL_TOL: f64 = 1e-5;
const ZERO_CLAMP: f64 = 1e-13;
const MAX_PIVOTS: usize = 8_192;

/// Outcome of solving a linear program.
#[derive(Debug, Clone, PartialEq)]
pub enum LpStatus {
    /// Certified optimal solution with verified primal and dual witnesses.
    Optimal(LpSolution),
    /// Constraints `A x <= b, x >= 0` have no feasible solution.
    Infeasible,
    /// Objective can grow without bound on the feasible region.
    Unbounded,
}

/// Optimal primal and dual witness vectors returned by [`solve_lp`].
#[derive(Debug, Clone, PartialEq)]
pub struct LpSolution {
    /// Optimal objective value `c^T x == b^T y`.
    pub objective: f64,
    /// Primal decision vector `x >= 0`.
    pub primal: Vec<f64>,
    /// Dual shadow prices `y >= 0` associated with `A x <= b`.
    pub dual: Vec<f64>,
}

/// Numerical or input validation error raised by [`solve_lp`].
#[derive(Debug, Clone, PartialEq)]
pub struct LpError(pub String);

impl fmt::Display for LpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LpError {}

impl LpError {
    /// Returns the stable `SCREAMING_SNAKE_CASE` error identifier (`SHIP_GATE.md` `:26`).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "LP_ERROR"
    }
}

impl league_core::ToStructuredError for LpError {
    fn to_structured_error(&self) -> league_core::StructuredError {
        league_core::StructuredError::new(
            self.code(),
            self.to_string(),
            "supply finite LP constraint, rhs, and objective arrays with matching dimensions",
            false,
        )
    }
}

/// Solves `maximize c^T x` subject to `A x <= b` and `x >= 0`.
pub fn solve_lp(a: &[Vec<f64>], b: &[f64], c: &[f64]) -> Result<LpStatus, LpError> {
    let m = b.len();
    let n = c.len();
    if a.len() != m {
        return Err(LpError(format!(
            "constraint row count {} does not match rhs length {}",
            a.len(),
            m
        )));
    }
    for (row_idx, row) in a.iter().enumerate() {
        if row.len() != n {
            return Err(LpError(format!(
                "constraint row {row_idx} width {} does not match objective length {}",
                row.len(),
                n
            )));
        }
        if row.iter().any(|v| !v.is_finite()) {
            return Err(LpError(format!(
                "constraint row {row_idx} contains non-finite value"
            )));
        }
    }
    if b.iter().any(|v| !v.is_finite()) || c.iter().any(|v| !v.is_finite()) {
        return Err(LpError(
            "objective or rhs contains non-finite value".to_owned(),
        ));
    }

    if n == 0 {
        let min_rhs = b.iter().copied().fold(0.0_f64, f64::min);
        if min_rhs < 0.0 && b.iter().any(|&rhs| rhs < -FEAS_TOL * rhs.abs().max(1e-30)) {
            return Ok(LpStatus::Infeasible);
        }
        return Ok(LpStatus::Optimal(LpSolution {
            objective: 0.0,
            primal: Vec::new(),
            dual: vec![0.0; m],
        }));
    }

    let obj_scale = pow2_scale_for_magnitude(c.iter().map(|v| v.abs()).fold(0.0_f64, f64::max));

    if m == 0 {
        if c.iter().any(|&coeff| coeff * obj_scale > PIVOT_TOL) {
            return Ok(LpStatus::Unbounded);
        }
        return Ok(LpStatus::Optimal(LpSolution {
            objective: 0.0,
            primal: vec![0.0; n],
            dual: Vec::new(),
        }));
    }

    // Row equilibration plus a single global objective scale, via exact (rounding-error-free)
    // power-of-two factors, so `PIVOT_TOL`/`FEAS_TOL`/`DUAL_TOL` remain unit-invariant across
    // arbitrarily extreme commodity unit restatements (`#46`).
    //
    // Scaling every row `i` of `A x <= b` by its own positive factor `r_i` (`A' = diag(r) A`,
    // `b' = diag(r) b`) leaves the feasible set — and hence the optimal `x` — *exactly*
    // unchanged (multiplying both sides of an inequality by the same positive number never
    // changes its solution set), so **no primal unscaling is ever needed**. Separately scaling
    // the whole objective by one positive factor `g` (`c' = g c`) leaves `argmax` unchanged too
    // (maximizing `g * (c^T x)` for `g > 0` has the same optimizer as maximizing `c^T x`), so this
    // is purely about bringing the *objective row's* magnitude in line with `PIVOT_TOL` as well,
    // independent of whatever row scaling did for the constraint rows.
    //
    // Only the dual needs correcting: by LP duality, scaling row `i` by `r_i` and the objective by
    // `g` transforms `min b^T y s.t. A^T y >= c, y >= 0` into `min (r.*b)^T y' s.t.
    // (diag(r) A)^T y' >= g c, y' >= 0` ⟺ `A^T (r .* y') >= g c` ⟺ `A^T ((r .* y') / g) >= c`, so
    // `y_true = (r .* y_solved) / g`.
    //
    // Unlike also scaling columns (one factor per *variable*), this never fights whatever
    // deliberate per-variable magnitude [`crate::feasibility`] already built into the matrix
    // (e.g. a converter run-count column that is legitimately `O(1)` in one row's capacity bound
    // but `O(S)` in another row's extreme-unit-scale material-balance bound): row scaling treats
    // every row as a self-contained unit (as every row in this crate's LPs already is, by
    // construction, after `#46`), without ever touching what a column "means".
    let row_scale: Vec<f64> = (0..m)
        .map(|i| {
            let max_abs = a[i].iter().map(|v| v.abs()).fold(b[i].abs(), f64::max);
            pow2_scale_for_magnitude(max_abs)
        })
        .collect();
    if row_scale.iter().all(|&r| r == 1.0) && obj_scale == 1.0 {
        return solve_lp_core(a, b, c, m, n);
    }

    let a_eq: Vec<Vec<f64>> = a
        .iter()
        .enumerate()
        .map(|(i, row)| row.iter().map(|&v| v * row_scale[i]).collect())
        .collect();
    let b_eq: Vec<f64> = b
        .iter()
        .zip(row_scale.iter())
        .map(|(&bi, &ri)| bi * ri)
        .collect();
    let c_eq: Vec<f64> = c.iter().map(|&ci| ci * obj_scale).collect();

    match solve_lp_core(&a_eq, &b_eq, &c_eq, m, n)? {
        LpStatus::Optimal(sol) => {
            let primal = sol.primal;
            let dual: Vec<f64> = sol
                .dual
                .iter()
                .zip(row_scale.iter())
                .map(|(&yi, &ri)| (yi * ri) / obj_scale)
                .collect();
            let primal_obj: f64 = c.iter().zip(primal.iter()).map(|(&ci, &xi)| ci * xi).sum();
            verify_kkt_certificate(a, b, c, &primal, &dual, primal_obj)?;
            Ok(LpStatus::Optimal(LpSolution {
                objective: primal_obj,
                primal,
                dual,
            }))
        }
        other => Ok(other),
    }
}

/// Returns exact `2^exp` via direct IEEE-754 bit construction (sign `0`, mantissa `0`), clamping
/// `exp` to the normal `f64` exponent range so the result is always finite and nonzero; used to
/// build row/objective scale factors that introduce *zero* additional floating-point rounding
/// error (unlike an arbitrary-base scale, multiplying by an exact power of two only shifts the
/// exponent) (`#46`).
fn exact_pow2(exp: i32) -> f64 {
    let clamped = exp.clamp(-1022, 1023);
    f64::from_bits(((1023 + clamped) as u64) << 52)
}

/// Returns the power-of-two factor nearest to `1.0 / magnitude`, i.e. the exact scale that
/// brings `|magnitude|` closest to `1.0` on a log2 scale; returns `1.0` for non-finite or
/// non-positive `magnitude` (nothing to scale).
fn pow2_scale_for_magnitude(magnitude: f64) -> f64 {
    if !magnitude.is_finite() || magnitude <= 0.0 {
        return 1.0;
    }
    exact_pow2(-(magnitude.log2().round() as i32))
}

fn solve_lp_core(
    a: &[Vec<f64>],
    b: &[f64],
    c: &[f64],
    m: usize,
    n: usize,
) -> Result<LpStatus, LpError> {
    let min_b_idx = b
        .iter()
        .enumerate()
        .min_by(|(_, x), (_, y)| x.total_cmp(y))
        .map(|(idx, _)| idx)
        .unwrap_or(0);

    let total_vars = n + m;
    let rhs_col = total_vars;
    let stride = rhs_col + 1;

    let (mut tableau, mut basis) = if b[min_b_idx] < -PIVOT_TOL {
        run_phase_one(a, b, m, n, min_b_idx)?
    } else {
        let mut tab = vec![0.0; (m + 1) * stride];
        for i in 0..m {
            let row = i * stride;
            tab[row..row + n].copy_from_slice(&a[i]);
            tab[row + n + i] = 1.0;
            tab[row + rhs_col] = b[i].max(0.0);
        }
        let bas: Vec<usize> = (0..m).map(|i| n + i).collect();
        (tab, bas)
    };

    if tableau.is_empty() {
        return Ok(LpStatus::Infeasible);
    }

    // Build Phase II objective row from original `c` and the feasible basis.
    let obj_off = m * stride;
    tableau[obj_off..obj_off + stride].fill(0.0);
    for (j, &cj) in c.iter().enumerate() {
        tableau[obj_off + j] = -cj;
    }
    for (row_idx, &b_var) in basis.iter().enumerate() {
        if b_var < n {
            let weight = c[b_var];
            if weight.abs() > 0.0 {
                let row_off = row_idx * stride;
                for col in 0..stride {
                    tableau[obj_off + col] += weight * tableau[row_off + col];
                }
            }
        }
    }

    match simplex_iterate(&mut tableau, &mut basis, total_vars, m, rhs_col, stride)? {
        SimplexOutcome::Unbounded => return Ok(LpStatus::Unbounded),
        SimplexOutcome::Optimal => {}
    }

    let mut primal = vec![0.0; n];
    for (row_idx, &b_var) in basis.iter().enumerate() {
        if b_var < n {
            let val = tableau[row_idx * stride + rhs_col];
            primal[b_var] = if val.abs() <= ZERO_CLAMP { 0.0 } else { val };
        }
    }
    let mut dual = vec![0.0; m];
    for (i, d) in dual.iter_mut().enumerate() {
        let val = tableau[obj_off + n + i];
        *d = if val.abs() <= ZERO_CLAMP { 0.0 } else { val };
    }

    let primal_obj: f64 = c.iter().zip(primal.iter()).map(|(&ci, &xi)| ci * xi).sum();
    verify_kkt_certificate(a, b, c, &primal, &dual, primal_obj)?;

    Ok(LpStatus::Optimal(LpSolution {
        objective: primal_obj,
        primal,
        dual,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimplexOutcome {
    Optimal,
    Unbounded,
}

fn run_phase_one(
    a: &[Vec<f64>],
    b: &[f64],
    m: usize,
    n: usize,
    most_neg_row: usize,
) -> Result<(Vec<f64>, Vec<usize>), LpError> {
    let aux_col = n + m;
    let rhs_col = aux_col + 1;
    let p1_stride = rhs_col + 1;
    let mut tab = vec![0.0; (m + 1) * p1_stride];
    for i in 0..m {
        let row = i * p1_stride;
        tab[row..row + n].copy_from_slice(&a[i]);
        tab[row + n + i] = 1.0;
        tab[row + aux_col] = -1.0;
        tab[row + rhs_col] = b[i];
    }
    tab[m * p1_stride + aux_col] = 1.0;

    let mut basis: Vec<usize> = (0..m).map(|i| n + i).collect();
    pivot(&mut tab, &mut basis, most_neg_row, aux_col, m, p1_stride)?;

    match simplex_iterate(&mut tab, &mut basis, aux_col + 1, m, rhs_col, p1_stride)? {
        SimplexOutcome::Unbounded => {
            return Err(LpError(
                "Phase I auxiliary LP reported unbounded".to_owned(),
            ));
        }
        SimplexOutcome::Optimal => {}
    }

    if tab[m * p1_stride + rhs_col] < -FEAS_TOL {
        return Ok((Vec::new(), Vec::new()));
    }

    for row_idx in 0..m {
        if basis[row_idx] == aux_col {
            let row = row_idx * p1_stride;
            if tab[row + rhs_col].abs() > FEAS_TOL {
                return Ok((Vec::new(), Vec::new()));
            }
            tab[row + rhs_col] = 0.0;
            if let Some((col, _)) = (0..aux_col)
                .filter_map(|j| {
                    let v = tab[row + j].abs();
                    if v > PIVOT_TOL { Some((j, v)) } else { None }
                })
                .max_by(|(_, lhs), (_, rhs)| lhs.total_cmp(rhs))
            {
                pivot(&mut tab, &mut basis, row_idx, col, m, p1_stride)?;
            } else {
                basis[row_idx] = usize::MAX;
            }
        }
    }

    let p2_stride = aux_col + 1;
    let mut reduced = vec![0.0; (m + 1) * p2_stride];
    for r in 0..=m {
        let src = r * p1_stride;
        let dst = r * p2_stride;
        reduced[dst..dst + aux_col].copy_from_slice(&tab[src..src + aux_col]);
        reduced[dst + aux_col] = tab[src + rhs_col];
    }

    Ok((reduced, basis))
}

fn simplex_iterate(
    tableau: &mut [f64],
    basis: &mut [usize],
    num_vars: usize,
    m: usize,
    rhs_col: usize,
    stride: usize,
) -> Result<SimplexOutcome, LpError> {
    let obj_off = m * stride;
    for _ in 0..MAX_PIVOTS {
        let entering = (0..num_vars).find(|&j| tableau[obj_off + j] < -PIVOT_TOL);
        let Some(enter_col) = entering else {
            return Ok(SimplexOutcome::Optimal);
        };

        let mut best: Option<(usize, f64, usize)> = None;
        for (row_idx, &leave_var) in basis.iter().enumerate().take(m) {
            let row_off = row_idx * stride;
            let coeff = tableau[row_off + enter_col];
            if coeff > PIVOT_TOL {
                let rhs = tableau[row_off + rhs_col].max(0.0);
                let ratio = rhs / coeff;
                let replace = match best {
                    None => true,
                    Some((_, best_ratio, best_var)) => {
                        ratio < best_ratio - 1e-12
                            || ((ratio - best_ratio).abs() <= 1e-12 && leave_var < best_var)
                    }
                };
                if replace {
                    best = Some((row_idx, ratio, leave_var));
                }
            }
        }

        let Some((leave_row, _, _)) = best else {
            return Ok(SimplexOutcome::Unbounded);
        };

        pivot(tableau, basis, leave_row, enter_col, m, stride)?;
    }

    Err(LpError(format!(
        "simplex exceeded iteration limit ({MAX_PIVOTS})"
    )))
}

fn pivot(
    tableau: &mut [f64],
    basis: &mut [usize],
    pivot_row: usize,
    pivot_col: usize,
    m: usize,
    stride: usize,
) -> Result<(), LpError> {
    let p_off = pivot_row * stride;
    let scale = tableau[p_off + pivot_col];
    if !scale.is_finite() || scale.abs() <= 1e-15 {
        return Err(LpError(format!(
            "degenerate pivot at ({pivot_row}, {pivot_col}) with value {scale}"
        )));
    }
    let inv_scale = 1.0 / scale;
    for cell in &mut tableau[p_off..p_off + stride] {
        *cell *= inv_scale;
        if cell.abs() <= ZERO_CLAMP {
            *cell = 0.0;
        }
    }
    tableau[p_off + pivot_col] = 1.0;

    for row_idx in 0..=m {
        if row_idx == pivot_row {
            continue;
        }
        let r_off = row_idx * stride;
        let factor = tableau[r_off + pivot_col];
        if factor == 0.0 {
            continue;
        }
        for col in 0..stride {
            let updated = tableau[r_off + col] - factor * tableau[p_off + col];
            tableau[r_off + col] = if updated.abs() <= ZERO_CLAMP {
                0.0
            } else {
                updated
            };
        }
        tableau[r_off + pivot_col] = 0.0;
    }

    basis[pivot_row] = pivot_col;
    Ok(())
}

/// Number of floating-point ULPs (relative to the largest term magnitude actually summed) of
/// slack folded into every [`verify_kkt_certificate`] tolerance on top of the fixed
/// `FEAS_TOL`/`DUAL_TOL` business tolerances, so that the *rounding-error* budget (which grows
/// with the magnitude of the terms being summed, not with `FEAS_TOL`/`DUAL_TOL` themselves) stays
/// unit-invariant across arbitrarily extreme commodity unit restatements (`#46`); negligible
/// (`< 1e-12`) at the nominal `O(1)`-`O(10)` magnitudes every pre-`#46` test already exercises.
const ROUNDING_FLOOR_ULPS: f64 = 1024.0;

/// Returns an absolute rounding-error floor of [`ROUNDING_FLOOR_ULPS`] times [`f64::EPSILON`]
/// relative to `term_scale` (the largest-magnitude individual addend contributing to a KKT sum),
/// so comparisons against sums of large-magnitude terms are not held to an unconditionally
/// absolute tolerance that only makes sense at `O(1)` commodity unit scales.
fn rounding_floor(term_scale: f64) -> f64 {
    ROUNDING_FLOOR_ULPS * f64::EPSILON * term_scale.abs()
}

fn verify_kkt_certificate(
    a: &[Vec<f64>],
    b: &[f64],
    c: &[f64],
    primal: &[f64],
    dual: &[f64],
    primal_obj: f64,
) -> Result<(), LpError> {
    for &x in primal {
        if !x.is_finite() || x < -FEAS_TOL - rounding_floor(x) {
            return Err(LpError(format!("primal non-negativity violated: {x}")));
        }
    }
    for (i, row) in a.iter().enumerate() {
        let mut lhs = 0.0_f64;
        let mut term_scale = 0.0_f64;
        for (&aij, &xj) in row.iter().zip(primal.iter()) {
            let term = aij * xj;
            lhs += term;
            term_scale = term_scale.max(term.abs());
        }
        let tol = FEAS_TOL * (1.0 + b[i].abs()) + rounding_floor(term_scale.max(b[i].abs()));
        if lhs > b[i] + tol {
            return Err(LpError(format!(
                "primal constraint {i} violated: {lhs} > {}",
                b[i]
            )));
        }
    }

    for &y in dual {
        if !y.is_finite() || y < -FEAS_TOL - rounding_floor(y) {
            return Err(LpError(format!("dual non-negativity violated: {y}")));
        }
    }
    for (j, &cj) in c.iter().enumerate() {
        let mut lhs = 0.0_f64;
        let mut term_scale = 0.0_f64;
        for (row, &yi) in a.iter().zip(dual.iter()) {
            let term = row[j] * yi;
            lhs += term;
            term_scale = term_scale.max(term.abs());
        }
        let tol = DUAL_TOL * (1.0 + cj.abs()) + rounding_floor(term_scale.max(cj.abs()));
        if lhs < cj - tol {
            return Err(LpError(format!(
                "dual constraint {j} violated: {lhs} < {cj}"
            )));
        }
    }

    let dual_obj: f64 = b.iter().zip(dual.iter()).map(|(&bi, &yi)| bi * yi).sum();
    let gap = (primal_obj - dual_obj).abs();
    let gap_tol = DUAL_TOL * (1.0 + primal_obj.abs() + dual_obj.abs())
        + rounding_floor(primal_obj.abs().max(dual_obj.abs()));
    if !gap.is_finite() || gap > gap_tol {
        return Err(LpError(format!(
            "strong duality gap {gap} exceeds tolerance {gap_tol} (primal={primal_obj}, dual={dual_obj})"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solves_basic_bounded_and_equality_lp() {
        let a = vec![vec![1.0, 0.0], vec![0.0, 2.0], vec![3.0, 2.0]];
        let b = vec![4.0, 12.0, 18.0];
        let c = vec![3.0, 5.0];
        let Ok(LpStatus::Optimal(sol)) = solve_lp(&a, &b, &c) else {
            panic!("expected optimal solution");
        };
        assert!((sol.objective - 36.0).abs() < 1e-6);
        assert!((sol.primal[0] - 2.0).abs() < 1e-6);
        assert!((sol.primal[1] - 6.0).abs() < 1e-6);
    }

    #[test]
    fn handles_phase_one_negative_rhs_and_infeasibility() {
        let a = vec![vec![-1.0, -1.0], vec![1.0, 0.0], vec![0.0, 1.0]];
        let b = vec![-3.0, 2.0, 4.0];
        let c = vec![1.0, 2.0];
        let Ok(LpStatus::Optimal(sol)) = solve_lp(&a, &b, &c) else {
            panic!("expected optimal solution");
        };
        assert!((sol.objective - 10.0).abs() < 1e-6);

        let a_inf = vec![vec![1.0, 1.0], vec![-1.0, -1.0]];
        let b_inf = vec![1.0, -3.0];
        let c_inf = vec![1.0, 1.0];
        assert_eq!(solve_lp(&a_inf, &b_inf, &c_inf), Ok(LpStatus::Infeasible));
    }

    #[test]
    fn handles_unbounded_zero_dimensions_and_redundant_rows() {
        let a_unb = vec![vec![-1.0, 1.0]];
        let b_unb = vec![0.0];
        let c_unb = vec![1.0, -1.0];
        assert_eq!(solve_lp(&a_unb, &b_unb, &c_unb), Ok(LpStatus::Unbounded));

        assert!(matches!(solve_lp(&[], &[], &[]), Ok(LpStatus::Optimal(_))));
        assert_eq!(solve_lp(&[vec![]], &[-1.0], &[]), Ok(LpStatus::Infeasible));

        assert_eq!(solve_lp(&[], &[], &[1.0]), Ok(LpStatus::Unbounded));
        assert!(matches!(
            solve_lp(&[], &[], &[-2.0]),
            Ok(LpStatus::Optimal(_))
        ));

        let a_eq = vec![vec![1.0, 1.0], vec![-1.0, -1.0], vec![-1.0, -1.0]];
        let b_eq = vec![2.0, -2.0, -2.0];
        let c_eq = vec![1.0, 3.0];
        let Ok(LpStatus::Optimal(sol)) = solve_lp(&a_eq, &b_eq, &c_eq) else {
            panic!("redundant equality LP should solve cleanly");
        };
        assert!((sol.objective - 6.0).abs() < 1e-6);
    }

    #[test]
    fn validates_dimensions_and_finiteness() {
        assert!(solve_lp(&[], &[1.0], &[1.0]).is_err());
        assert!(solve_lp(&[vec![1.0]], &[1.0], &[1.0, 2.0]).is_err());
        assert!(solve_lp(&[vec![f64::NAN]], &[1.0], &[1.0]).is_err());
        let err = LpError("bad".to_owned());
        assert_eq!(err.to_string(), "bad");
    }

    #[test]
    fn unconstrained_m_zero_respects_objective_scale_invariance() {
        assert_eq!(solve_lp(&[], &[], &[1e-12]), Ok(LpStatus::Unbounded));
        assert_eq!(solve_lp(&[], &[], &[1e-200]), Ok(LpStatus::Unbounded));
        assert_eq!(solve_lp(&[], &[], &[1e12]), Ok(LpStatus::Unbounded));
        assert!(matches!(
            solve_lp(&[], &[], &[-1e-12]),
            Ok(LpStatus::Optimal(sol)) if sol.objective == 0.0
        ));
    }

    #[test]
    fn phase_one_aux_cleanup_zeroes_residual_without_negative_basic_rhs() {
        let a = vec![vec![-1.0, -1.0], vec![1.0, 0.0], vec![0.0, 1.0]];
        let b = vec![-1.0, 0.5, 0.5 - 2.4e-6];
        let c = vec![1.0, 1.0];

        let Ok((tab, basis)) = run_phase_one(&a, &b, 3, 2, 0) else {
            panic!("run_phase_one should succeed");
        };
        assert!(!tab.is_empty());
        let stride = 2 + 3 + 1;
        for row_idx in 0..3 {
            assert_ne!(basis[row_idx], 2 + 3);
            assert!(
                tab[row_idx * stride + (2 + 3)] >= -ZERO_CLAMP,
                "row {row_idx} returned negative basic rhs {}",
                tab[row_idx * stride + (2 + 3)]
            );
        }

        let Ok(LpStatus::Optimal(sol)) = solve_lp(&a, &b, &c) else {
            panic!("near-feasible LP with Phase-I residual within FEAS_TOL must solve cleanly");
        };
        assert!((sol.primal[0] + sol.primal[1] - 1.0).abs() <= 1e-5);
    }
}
