//! The numerics of the quota-weight fit: a robust non-negative least squares
//! over a handful of terms.
//!
//! There are at most five terms (four token classes and the background
//! rate), so the non-negative solution is found exactly, by solving every
//! subset of terms and keeping the best one whose coefficients are all
//! non-negative. No iterative active-set method and no linear algebra crate
//! is needed at this size.

/// A positive residual this many robust standard deviations above zero is
/// treated as usage the model does not cover and is down-weighted.
pub const HUBER_THRESHOLD: f64 = 2.5;

/// Variance inflation above which a term is treated as not separable from
/// the others at all, whatever the residual noise says. Exactly proportional
/// columns reach about `1 / (2 * RIDGE)`.
const SINGULAR_INFLATION: f64 = 1.0e8;
/// Added to the diagonal of the scaled normal matrix before inverting it, so
/// that exactly proportional columns give a huge variance, not a failure.
const RIDGE: f64 = 1.0e-10;
const PIVOT_FLOOR: f64 = 1.0e-12;
const NEGATIVE_TOLERANCE: f64 = 1.0e-9;
const SCALE_FLOOR: f64 = 1.0e-12;
const MAX_ITERATIONS: usize = 50;
const CONVERGED: f64 = 1.0e-9;

/// One observation: a time block of quota movement.
pub(crate) struct Observation {
    /// Quota movement in percentage points.
    pub y: f64,
    /// One value per fitted term.
    pub x: Vec<f64>,
    /// Whether the engine recorded tokens in the block. Residual noise is
    /// measured over these: a block with no tokens has almost none.
    pub active: bool,
}

/// Uncertainty of the fitted terms. Absent when there are no more active
/// observations than terms, where residuals say nothing about noise.
pub(crate) struct Uncertainty {
    /// Row-major covariance of the coefficients, in their own units.
    pub covariance: Vec<f64>,
    /// Per term: true when it cannot be separated from another term at all.
    pub singular: Vec<bool>,
}

pub(crate) struct FitOutput {
    /// One non-negative coefficient per term.
    pub coefficients: Vec<f64>,
    /// `y` minus the fitted value, per observation.
    pub residuals: Vec<f64>,
    /// Robust weight per observation; below one means down-weighted.
    pub weights: Vec<f64>,
    pub uncertainty: Option<Uncertainty>,
}

/// Fit `y = x . coefficients` with every coefficient non-negative.
///
/// Only large *positive* residuals are down-weighted (one-sided Huber
/// weights, iterated to convergence). Usage outside the engine can only add
/// quota movement, so a block that moved far more than its tokens explain is
/// suspect; one that moved far less is evidence against the model and keeps
/// full weight.
///
/// `noise_floor` is a lower bound on the standard deviation of `y`, in
/// percentage points: the rounding the provider applies to its readings.
/// Every term must have a non-zero column.
pub(crate) fn fit(observations: &[Observation], terms: usize, noise_floor: f64) -> FitOutput {
    let scales: Vec<f64> = (0..terms)
        .map(|term| {
            observations
                .iter()
                .map(|o| o.x[term] * o.x[term])
                .sum::<f64>()
                .sqrt()
                .max(f64::MIN_POSITIVE)
        })
        .collect();
    let rows: Vec<Vec<f64>> = observations
        .iter()
        .map(|o| o.x.iter().zip(&scales).map(|(x, scale)| x / scale).collect())
        .collect();
    let y: Vec<f64> = observations.iter().map(|o| o.y).collect();
    let active: Vec<bool> = observations.iter().map(|o| o.active).collect();

    let mut weights = vec![1.0; observations.len()];
    let mut scaled = vec![0.0; terms];
    let mut residuals = y.clone();
    for iteration in 0..MAX_ITERATIONS {
        scaled = non_negative_solution(&rows, &y, &weights, terms);
        residuals = rows.iter().zip(&y).map(|(row, y)| y - dot(row, &scaled)).collect();
        let limit = HUBER_THRESHOLD * robust_scale(&residuals, &active).max(noise_floor).max(SCALE_FLOOR);
        let next: Vec<f64> = residuals
            .iter()
            .map(|residual| if *residual > limit { limit / residual } else { 1.0 })
            .collect();
        let change = weights
            .iter()
            .zip(&next)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        if change < CONVERGED || iteration + 1 == MAX_ITERATIONS {
            break;
        }
        weights = next;
    }

    let uncertainty = uncertainty(&rows, &residuals, &weights, &active, &scales, noise_floor);
    FitOutput {
        coefficients: scaled.iter().zip(&scales).map(|(value, scale)| value / scale).collect(),
        residuals,
        weights,
        uncertainty,
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// 1.4826 times the median absolute residual of the active observations: a
/// standard deviation estimate that a minority of contaminated blocks cannot
/// inflate.
fn robust_scale(residuals: &[f64], active: &[bool]) -> f64 {
    let mut magnitudes: Vec<f64> = residuals
        .iter()
        .zip(active)
        .filter(|(_, active)| **active)
        .map(|(residual, _)| residual.abs())
        .collect();
    if magnitudes.is_empty() {
        return 0.0;
    }
    magnitudes.sort_by(f64::total_cmp);
    let mid = magnitudes.len() / 2;
    let median = if magnitudes.len() % 2 == 1 {
        magnitudes[mid]
    } else {
        (magnitudes[mid - 1] + magnitudes[mid]) / 2.0
    };
    1.4826 * median
}

fn normal_equations(rows: &[Vec<f64>], y: &[f64], weights: &[f64], terms: usize) -> (Vec<f64>, Vec<f64>) {
    let mut gram = vec![0.0; terms * terms];
    let mut rhs = vec![0.0; terms];
    for ((row, y), weight) in rows.iter().zip(y).zip(weights) {
        for a in 0..terms {
            rhs[a] += weight * row[a] * y;
            for b in 0..terms {
                gram[a * terms + b] += weight * row[a] * row[b];
            }
        }
    }
    (gram, rhs)
}

/// The weighted least squares solution with every coefficient non-negative.
///
/// That solution is an ordinary least squares solution on its own support,
/// and every subset solution with non-negative coefficients is a feasible
/// point, so the best feasible subset solution is the constrained optimum.
fn non_negative_solution(rows: &[Vec<f64>], y: &[f64], weights: &[f64], terms: usize) -> Vec<f64> {
    let (gram, rhs) = normal_equations(rows, y, weights, terms);
    let error = |candidate: &[f64]| -> f64 {
        rows.iter()
            .zip(y)
            .zip(weights)
            .map(|((row, y), weight)| weight * (y - dot(row, candidate)).powi(2))
            .sum()
    };
    let mut best = vec![0.0; terms];
    let mut best_error = error(&best);
    for mask in 1u32..(1u32 << terms) {
        let support: Vec<usize> = (0..terms).filter(|term| mask & (1 << term) != 0).collect();
        let size = support.len();
        let mut matrix = vec![0.0; size * size];
        for (a, term_a) in support.iter().enumerate() {
            for (b, term_b) in support.iter().enumerate() {
                matrix[a * size + b] = gram[term_a * terms + term_b];
            }
        }
        if !cholesky(&mut matrix, size) {
            continue;
        }
        let target: Vec<f64> = support.iter().map(|term| rhs[*term]).collect();
        let solution = cholesky_solve(&matrix, size, &target);
        let largest = solution.iter().fold(0.0_f64, |acc, value| acc.max(value.abs()));
        if solution
            .iter()
            .any(|value| *value < -NEGATIVE_TOLERANCE * (1.0 + largest))
        {
            continue;
        }
        let mut candidate = vec![0.0; terms];
        for (term, value) in support.iter().zip(&solution) {
            candidate[*term] = value.max(0.0);
        }
        let candidate_error = error(&candidate);
        if candidate_error < best_error {
            best = candidate;
            best_error = candidate_error;
        }
    }
    best
}

/// In-place Cholesky factorisation of a row-major symmetric matrix; the
/// lower triangle receives the factor. False when a pivot is not safely
/// positive, which means the columns are not independent.
fn cholesky(matrix: &mut [f64], size: usize) -> bool {
    for column in 0..size {
        for row in column..size {
            let mut sum = matrix[row * size + column];
            for k in 0..column {
                sum -= matrix[row * size + k] * matrix[column * size + k];
            }
            if row == column {
                if sum <= PIVOT_FLOOR {
                    return false;
                }
                matrix[row * size + column] = sum.sqrt();
            } else {
                matrix[row * size + column] = sum / matrix[column * size + column];
            }
        }
    }
    true
}

fn cholesky_solve(factor: &[f64], size: usize, target: &[f64]) -> Vec<f64> {
    let mut forward = vec![0.0; size];
    for row in 0..size {
        let mut sum = target[row];
        for k in 0..row {
            sum -= factor[row * size + k] * forward[k];
        }
        forward[row] = sum / factor[row * size + row];
    }
    let mut solution = vec![0.0; size];
    for row in (0..size).rev() {
        let mut sum = forward[row];
        for k in row + 1..size {
            sum -= factor[k * size + row] * solution[k];
        }
        solution[row] = sum / factor[row * size + row];
    }
    solution
}

/// Covariance of the unconstrained fit over every term.
///
/// The residual variance comes from the active observations only, floored at
/// the rounding noise. Using the unconstrained covariance for a constrained
/// fit overstates the uncertainty of a coefficient held at zero, which errs
/// toward refusing.
fn uncertainty(
    rows: &[Vec<f64>],
    residuals: &[f64],
    weights: &[f64],
    active: &[bool],
    scales: &[f64],
    noise_floor: f64,
) -> Option<Uncertainty> {
    let terms = scales.len();
    let active_count = active.iter().filter(|active| **active).count();
    if active_count <= terms {
        return None;
    }
    let weighted_error: f64 = residuals
        .iter()
        .zip(weights)
        .zip(active)
        .filter(|(_, active)| **active)
        .map(|((residual, weight), _)| weight * residual * residual)
        .sum();
    let variance = (weighted_error / (active_count - terms) as f64).max(noise_floor * noise_floor);

    let mut gram = vec![0.0; terms * terms];
    for (row, weight) in rows.iter().zip(weights) {
        for a in 0..terms {
            for b in 0..terms {
                gram[a * terms + b] += weight * row[a] * row[b];
            }
        }
    }
    let diagonal: Vec<f64> = (0..terms).map(|term| gram[term * terms + term]).collect();
    for term in 0..terms {
        gram[term * terms + term] += RIDGE;
    }
    if !cholesky(&mut gram, terms) {
        return None;
    }
    let mut inverse = vec![0.0; terms * terms];
    for column in 0..terms {
        let mut unit = vec![0.0; terms];
        unit[column] = 1.0;
        let solved = cholesky_solve(&gram, terms, &unit);
        for row in 0..terms {
            inverse[row * terms + column] = solved[row];
        }
    }
    let singular = (0..terms)
        .map(|term| inverse[term * terms + term] * diagonal[term] > SINGULAR_INFLATION)
        .collect();
    let mut covariance = vec![0.0; terms * terms];
    for a in 0..terms {
        for b in 0..terms {
            covariance[a * terms + b] = variance * inverse[a * terms + b] / (scales[a] * scales[b]);
        }
    }
    Some(Uncertainty { covariance, singular })
}
