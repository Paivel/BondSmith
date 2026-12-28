//! Clean-room complex Burg Maximum Entropy / Levinson-Durbin autoregressive (AR)
//! linear prediction for 1D FIDs and 2D indirect (`t1`) interferograms.
//!
//! Reference: J. P. Burg (1967, 1975), *Maximum Entropy Spectral Analysis*.
//! Because every reflection coefficient `k_m` is bounded strictly inside the unit disk
//! (`|k_m| < 1`), all AR filter poles lie inside the unit circle and extrapolation is
//! unconditionally stable without matrix inversion.

use num_complex::Complex64;
use serde::{Deserialize, Serialize};

const ZERO: Complex64 = Complex64::new(0.0, 0.0);

/// Default autoregressive model order used when `order == 0` or default-constructed.
pub const DEFAULT_LP_ORDER: usize = 16;
/// Maximum 1D Burg AR model order.
pub const MAX_LP_1D_ORDER: usize = 64;
/// Maximum 2D F1 Burg AR model order.
pub const MAX_LP_2D_ORDER: usize = 32;
/// Maximum number of backward-predicted initial points in 1D LP.
pub const MAX_LP_1D_BACKWARD_POINTS: usize = 64;
/// Maximum number of forward-extrapolated points in 1D LP.
pub const MAX_LP_1D_FORWARD_POINTS: usize = 8192;
/// Maximum number of forward-extrapolated `t1` increments in 2D F1 LP.
pub const MAX_LP_2D_F1_POINTS: usize = 2048;

const FORWARD_MAX_REFLECTION: f64 = 0.999;
const BACKWARD_MAX_REFLECTION: f64 = 0.995;
const AMPLITUDE_CAP_MULTIPLIER: f64 = 4.0;

/// Linear prediction mode for 1D NMR FID processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum LinearPredictionMode {
    /// Linear prediction disabled.
    #[default]
    None,
    /// Forward extrapolation onto the tail of the FID to improve resolution.
    Forward,
    /// Backward prediction replacing corrupted initial samples (`0..backward_points`).
    Backward,
    /// Backward repair of initial samples followed by forward tail extrapolation.
    BackwardAndForward,
}

/// Configuration for 1D complex Burg AR linear prediction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LinearPredictionConfig {
    /// Prediction direction / enable mode.
    pub mode: LinearPredictionMode,
    /// Autoregressive model order (clamped to `1..=64`; `0` resolves to [`DEFAULT_LP_ORDER`]).
    pub order: usize,
    /// Number of complex points to extrapolate forward (`0..=8192`).
    pub forward_points: usize,
    /// Number of initial complex points to reconstruct backward (`0..=64`, `< fid.len() / 2`).
    pub backward_points: usize,
}

impl Default for LinearPredictionConfig {
    fn default() -> Self {
        Self {
            mode: LinearPredictionMode::None,
            order: DEFAULT_LP_ORDER,
            forward_points: 0,
            backward_points: 0,
        }
    }
}

/// Fit complex Burg AR prediction coefficients `a_1, ..., a_p` (`x[n] ≈ -sum_{j=1..p} a_j x[n - j]`)
/// with reflection coefficients clamped to `|k_m| <= max_reflection` (`< 1.0`).
fn fit_burg_ar(x: &[Complex64], order: usize, max_reflection: f64) -> Vec<Complex64> {
    let n = x.len();
    if order == 0 || n < 2 {
        return Vec::new();
    }
    let eff_order = order.min(n - 1);

    // Normalize by max component magnitude so AR estimation is scale-invariant and immune
    // to subnormal underflow or overflow on extreme spectrometer ADC scales.
    let mut scale = 0.0_f64;
    for z in x {
        if !(z.re.is_finite() && z.im.is_finite()) {
            return Vec::new();
        }
        scale = scale.max(z.re.abs().max(z.im.abs()));
    }
    if !(scale.is_finite() && scale > 0.0) {
        return Vec::new();
    }

    let mut forward: Vec<Complex64> = x
        .iter()
        .map(|z| Complex64::new(z.re / scale, z.im / scale))
        .collect();
    let mut backward = forward.clone();

    let power: f64 = forward.iter().map(Complex64::norm_sqr).sum();
    if !(power.is_finite() && power > 0.0) {
        return Vec::new();
    }

    let mut coeffs: Vec<Complex64> = Vec::with_capacity(eff_order);
    let mut prev: Vec<Complex64> = Vec::with_capacity(eff_order);
    let k_cap = max_reflection.clamp(0.0, 0.9999);

    for m in 1..=eff_order {
        let f_slice = &mut forward[m..n];
        let b_slice = &mut backward[m - 1..n - 1];

        let mut cross = ZERO;
        let mut energy = 0.0_f64;
        for (fi, bi) in f_slice.iter().zip(b_slice.iter()) {
            cross += fi * bi.conj();
            energy += fi.norm_sqr() + bi.norm_sqr();
        }
        if !energy.is_finite() || energy <= 1e-14 * power {
            break;
        }

        let mut k = (cross * -2.0) / energy;
        if !(k.re.is_finite() && k.im.is_finite()) {
            break;
        }
        let kn = k.norm();
        if kn > k_cap && kn > 0.0 {
            k *= k_cap / kn;
        }

        for (fi, bi) in f_slice.iter_mut().zip(b_slice.iter_mut()) {
            let (f0, b0) = (*fi, *bi);
            *fi = f0 + k * b0;
            *bi = b0 + k.conj() * f0;
        }
        // Shift updated backward prediction errors into position for order m + 1.
        backward.copy_within(m - 1..n - 1, m);

        prev.clear();
        prev.extend_from_slice(&coeffs);
        for (a, mirrored) in coeffs.iter_mut().zip(prev.iter().rev()) {
            *a += k * mirrored.conj();
        }
        coeffs.push(k);
    }

    coeffs
}

fn max_finite_norm(samples: &[Complex64]) -> f64 {
    samples
        .iter()
        .filter(|z| z.re.is_finite() && z.im.is_finite())
        .fold(0.0_f64, |acc, z| acc.max(z.norm()))
}

fn extrapolate_in_place(buf: &mut Vec<Complex64>, coeffs: &[Complex64], extra: usize, amp_cap: f64) {
    if extra == 0 {
        return;
    }
    if coeffs.is_empty() {
        buf.resize(buf.len() + extra, ZERO);
        return;
    }
    buf.reserve(extra);
    for _ in 0..extra {
        let mut acc = ZERO;
        for (a, past) in coeffs.iter().zip(buf.iter().rev()) {
            acc += a * past;
        }
        let mut pred = -acc;
        if !(pred.re.is_finite() && pred.im.is_finite()) {
            pred = ZERO;
        } else if amp_cap > 0.0 {
            let mag = pred.norm();
            if mag > amp_cap {
                pred *= amp_cap / mag;
            }
        }
        buf.push(pred);
    }
}

/// Apply clean-room complex Burg AR linear prediction to a 1D complex FID.
///
/// * Clamps `order` to `1..=64` (and `<= available_len / 2`), treating `0` as `16`.
/// * Clamps `backward_points` to `0..=64` (and strictly `< fid.len() / 2`).
/// * Clamps `forward_points` to `0..=8192`.
/// * For `Backward` / `BackwardAndForward`, fits Burg AR on the conjugate-reversed clean tail
///   `fid[backward_points..]` with `|k_m| <= 0.995` and amplitude capping, then replaces
///   `out[0..backward_points]` with the backward-predicted samples.
/// * For `Forward` / `BackwardAndForward`, fits Burg AR on the complex FID with `|k_m| <= 0.999`
///   and appends `forward_points` extrapolated complex samples.
#[must_use]
pub fn apply_linear_prediction_1d(
    fid: &[Complex64],
    cfg: &LinearPredictionConfig,
) -> Vec<Complex64> {
    if cfg.mode == LinearPredictionMode::None || fid.is_empty() {
        return fid.to_vec();
    }

    let order_req = if cfg.order == 0 {
        DEFAULT_LP_ORDER
    } else {
        cfg.order
    }
    .clamp(1, MAX_LP_1D_ORDER);

    let mut out = fid.to_vec();

    // Step 1: Backward prediction (repair corrupted initial points 0..bp).
    let do_backward = matches!(
        cfg.mode,
        LinearPredictionMode::Backward | LinearPredictionMode::BackwardAndForward
    );
    if do_backward && cfg.backward_points > 0 && fid.len() >= 4 {
        // Strictly `< fid.len() / 2` and `<= 64`.
        let max_bp = (fid.len() / 2).saturating_sub(1).min(MAX_LP_1D_BACKWARD_POINTS);
        let bp = cfg.backward_points.min(max_bp);
        if bp > 0 {
            let clean = &fid[bp..];
            let eff_order = order_req.min(clean.len() / 2);
            if eff_order >= 1 {
                let mut rev: Vec<Complex64> = clean.iter().rev().map(Complex64::conj).collect();
                let coeffs = fit_burg_ar(&rev, eff_order, BACKWARD_MAX_REFLECTION);
                let amp_cap = max_finite_norm(clean) * AMPLITUDE_CAP_MULTIPLIER;
                let base_len = rev.len();
                extrapolate_in_place(&mut rev, &coeffs, bp, amp_cap);
                for s in 0..bp {
                    out[bp - 1 - s] = rev[base_len + s].conj();
                }
            }
        }
    }

    // Step 2: Forward prediction (extrapolate tail by fp points).
    let do_forward = matches!(
        cfg.mode,
        LinearPredictionMode::Forward | LinearPredictionMode::BackwardAndForward
    );
    if do_forward && cfg.forward_points > 0 && out.len() >= 2 {
        let fp = cfg.forward_points.min(MAX_LP_1D_FORWARD_POINTS);
        let eff_order = order_req.min(out.len() / 2);
        if fp > 0 && eff_order >= 1 {
            let coeffs = fit_burg_ar(&out, eff_order, FORWARD_MAX_REFLECTION);
            let amp_cap = max_finite_norm(&out) * AMPLITUDE_CAP_MULTIPLIER;
            extrapolate_in_place(&mut out, &coeffs, fp, amp_cap);
        }
    }

    out
}

/// Apply forward complex Burg AR linear prediction along the indirect (`F1` / `t1`) dimension
/// of a 2D interferogram represented as `n_t1` rows of length `n_f2`.
///
/// * Clamps `order` to `1..=(n_t1 / 2).min(32)` (`0` resolves to `16`).
/// * Clamps `extra_t1_increments` to `0..=2048`.
/// * Handles empty or non-uniform row lengths gracefully without panicking.
#[must_use]
pub fn apply_linear_prediction_2d_f1(
    rows: &[Vec<Complex64>],
    order: usize,
    extra_t1_increments: usize,
) -> Vec<Vec<Complex64>> {
    let extra = extra_t1_increments.min(MAX_LP_2D_F1_POINTS);
    if rows.is_empty() || extra == 0 {
        return rows.to_vec();
    }
    let n_t1 = rows.len();
    let n_f2 = rows.iter().map(Vec::len).max().unwrap_or(0);
    if n_t1 < 2 || n_f2 == 0 {
        return rows.to_vec();
    }

    let order_req = if order == 0 { DEFAULT_LP_ORDER } else { order };
    let eff_order = order_req.clamp(1, MAX_LP_2D_ORDER).min(n_t1 / 2);
    if eff_order == 0 {
        return rows.to_vec();
    }

    let mut out: Vec<Vec<Complex64>> = Vec::with_capacity(n_t1 + extra);
    out.extend(rows.iter().cloned());
    for _ in 0..extra {
        out.push(vec![ZERO; n_f2]);
    }

    let mut col_buf: Vec<Complex64> = Vec::with_capacity(n_t1 + extra);
    for col in 0..n_f2 {
        col_buf.clear();
        for row in rows {
            col_buf.push(row.get(col).copied().unwrap_or(ZERO));
        }
        let coeffs = fit_burg_ar(&col_buf, eff_order, FORWARD_MAX_REFLECTION);
        let amp_cap = max_finite_norm(&col_buf) * AMPLITUDE_CAP_MULTIPLIER;
        extrapolate_in_place(&mut col_buf, &coeffs, extra, amp_cap);
        for (out_row, &val) in out[n_t1..].iter_mut().zip(&col_buf[n_t1..]) {
            out_row[col] = val;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use crate::fft::FftCache;

    use super::*;

    fn damped_sinusoid(n: usize, freq_norm: f64, decay: f64, amp: f64, phase: f64) -> Vec<Complex64> {
        (0..n)
            .map(|k| {
                let kf = k as f64;
                Complex64::from_polar(amp * (-decay * kf).exp(), phase + 2.0 * PI * freq_norm * kf)
            })
            .collect()
    }

    #[test]
    fn forward_burg_lp_1d_accurately_extends_truncated_damped_sinusoid() {
        let full_len = 256;
        let trunc_len = 128;
        // Realistic NMR decay rates (e.g. ~1-2 Hz lines at 6000 Hz SW => decay ~0.0005-0.001/pt).
        let true_fid: Vec<Complex64> = (0..full_len)
            .map(|k| {
                let kf = k as f64;
                let s1 = Complex64::from_polar(1.0 * (-0.0006 * kf).exp(), 2.0 * PI * 0.13 * kf + 0.3);
                let s2 = Complex64::from_polar(0.6 * (-0.0009 * kf).exp(), 2.0 * PI * (-0.21) * kf - 0.7);
                s1 + s2
            })
            .collect();

        let cfg = LinearPredictionConfig {
            mode: LinearPredictionMode::Forward,
            order: 16,
            forward_points: full_len - trunc_len,
            backward_points: 0,
        };
        let extended = apply_linear_prediction_1d(&true_fid[..trunc_len], &cfg);
        assert_eq!(extended.len(), full_len);
        assert!(extended.iter().all(|z| z.re.is_finite() && z.im.is_finite()));

        // Original prefix must be untouched.
        assert_eq!(&extended[..trunc_len], &true_fid[..trunc_len]);

        // Predicted tail must closely track the true damped multi-component sinusoid.
        let err_sq: f64 = extended[trunc_len..]
            .iter()
            .zip(&true_fid[trunc_len..])
            .map(|(p, t)| (p - t).norm_sqr())
            .sum();
        let ref_sq: f64 = true_fid[trunc_len..].iter().map(Complex64::norm_sqr).sum();
        let rel_rmse = (err_sq / ref_sq).sqrt();
        assert!(
            rel_rmse < 0.08,
            "forward Burg LP relative RMSE too high: {rel_rmse:.4}"
        );

        // And FFT peak positions of the extended FID must match the full ground-truth spectrum.
        let mut fft = FftCache::new();
        let spec_true = fft.bruker_spectrum(&true_fid, 1024);
        let spec_ext = fft.bruker_spectrum(&extended, 1024);
        let peak_true = spec_true
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.norm().total_cmp(&b.1.norm()))
            .unwrap()
            .0;
        let peak_ext = spec_ext
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.norm().total_cmp(&b.1.norm()))
            .unwrap()
            .0;
        assert_eq!(peak_true, peak_ext, "forward Burg LP shifted dominant resonance");
    }

    #[test]
    fn backward_burg_lp_1d_repairs_four_corrupted_initial_points() {
        let true_fid = damped_sinusoid(128, 0.17, 0.005, 2.0, 0.4);
        let mut corrupted = true_fid.clone();
        // Corrupt the first 4 samples with huge receiver-ringing spikes.
        corrupted[0] = Complex64::new(50.0, -40.0);
        corrupted[1] = Complex64::new(-30.0, 25.0);
        corrupted[2] = Complex64::new(18.0, 12.0);
        corrupted[3] = Complex64::new(-15.0, -10.0);

        let cfg = LinearPredictionConfig {
            mode: LinearPredictionMode::Backward,
            order: 12,
            forward_points: 0,
            backward_points: 4,
        };
        let repaired = apply_linear_prediction_1d(&corrupted, &cfg);
        assert_eq!(repaired.len(), true_fid.len());
        assert!(repaired.iter().all(|z| z.re.is_finite() && z.im.is_finite()));
        // Tail beyond backward_points is unchanged.
        assert_eq!(&repaired[4..], &true_fid[4..]);

        for i in 0..4 {
            let err = (repaired[i] - true_fid[i]).norm();
            let orig_err = (corrupted[i] - true_fid[i]).norm();
            assert!(
                err < 0.15 * true_fid[i].norm(),
                "point {i}: repaired {:?} vs true {:?} (err={err:.4}, orig_err={orig_err:.4})",
                repaired[i],
                true_fid[i]
            );
        }
    }

    #[test]
    fn forward_burg_lp_2d_f1_sharpens_16_increment_column_without_blowup() {
        let n_t1 = 16usize;
        let n_f2 = 8usize;
        let extra = 32usize;

        // Column 3 carries a clean damped t1 signal; other columns include zeros and noise.
        let mut rows: Vec<Vec<Complex64>> = vec![vec![ZERO; n_f2]; n_t1];
        let sig = damped_sinusoid(n_t1, 0.22, 0.03, 1.0, 0.0);
        for t in 0..n_t1 {
            rows[t][3] = sig[t];
            rows[t][5] = Complex64::new(0.01 * ((t as f64 * 1.7).sin()), 0.01 * ((t as f64 * 2.3).cos()));
        }

        let extended = apply_linear_prediction_2d_f1(&rows, 8, extra);
        assert_eq!(extended.len(), n_t1 + extra);
        for row in &extended {
            assert_eq!(row.len(), n_f2);
            assert!(row.iter().all(|z| z.re.is_finite() && z.im.is_finite()));
            // Zero column stays zero; no column blows up.
            assert_eq!(row[0], ZERO);
            for z in row {
                assert!(z.norm() < 5.0, "unexpected amplitude blowup: {}", z.norm());
            }
        }

        // Verify F1 FFT peak in column 3 is sharper (narrower FWHM) after LP extension.
        let mut fft = FftCache::new();
        let col_orig: Vec<Complex64> = rows.iter().map(|r| r[3]).collect();
        let col_lp: Vec<Complex64> = extended.iter().map(|r| r[3]).collect();
        let spec_orig = fft.bruker_spectrum(&col_orig, 256);
        let spec_lp = fft.bruker_spectrum(&col_lp, 256);

        let fwhm = |spec: &[Complex64]| -> usize {
            let mags: Vec<f64> = spec.iter().map(|z| z.norm()).collect();
            let (peak_i, &peak_v) = mags
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap();
            let half = 0.5 * peak_v;
            let right = (peak_i..mags.len()).take_while(|&i| mags[i] >= half).count();
            let left = (0..peak_i).rev().take_while(|&i| mags[i] >= half).count();
            left + right
        };

        let w_orig = fwhm(&spec_orig);
        let w_lp = fwhm(&spec_lp);
        assert!(
            w_lp < w_orig,
            "2D F1 LP must sharpen peak FWHM (orig={w_orig}, lp={w_lp})"
        );
    }

    #[test]
    fn linear_prediction_handles_empty_short_and_non_uniform_inputs() {
        let cfg = LinearPredictionConfig {
            mode: LinearPredictionMode::BackwardAndForward,
            order: 0,
            forward_points: 100,
            backward_points: 10,
        };
        assert!(apply_linear_prediction_1d(&[], &cfg).is_empty());
        let tiny = vec![Complex64::new(1.0, 0.0)];
        assert_eq!(apply_linear_prediction_1d(&tiny, &cfg), tiny);

        assert!(apply_linear_prediction_2d_f1(&[], 8, 16).is_empty());
        let ragged = vec![
            vec![Complex64::new(1.0, 0.0)],
            vec![Complex64::new(0.5, 0.5), Complex64::new(2.0, 0.0)],
            vec![Complex64::new(0.0, 0.5), Complex64::new(1.0, 1.0)],
            vec![Complex64::new(-0.25, 0.25), Complex64::new(0.0, 1.0)],
        ];
        let ext = apply_linear_prediction_2d_f1(&ragged, 4, 4);
        assert_eq!(ext.len(), 8);
        for row in &ext[4..] {
            assert_eq!(row.len(), 2);
            assert!(row.iter().all(|z| z.re.is_finite() && z.im.is_finite()));
        }
    }
}
