// SPDX-License-Identifier: GPL-3.0-only
//! Learned differential PAD — the second-stage veto on top of the analytic
//! gates (spec §6.4 + §10.3).
//!
//! The analytic gates in `namtor-pad` run first and are physics-based: they
//! refuse obvious spoofs (screen replay, flat print, cutout) without any
//! trained model. The learned PAD is Alibaba DAMO Academy's FLIR, a small
//! CNN trained on real near-infrared faces and attacks (#82). It judges the
//! face in the lit IR frame, cut out by [`face_crop`] exactly as the
//! pipeline it was trained for cuts it. **It is still a veto, never a
//! weighted term** (spec §6.6): the only outcomes are `Live` (proceed to
//! matching) or `Spoof` (refuse).
//!
//! ## Fail-closed semantics
//!
//! Every non-`Live` outcome refuses authentication:
//!
//! - analytic gate failure → refuse immediately, learned model is not run;
//! - analytic passes but the learned model is missing/unavailable →
//!   [`PadVerdict::Uncertain`] → treated as spoof → refuse;
//! - analytic passes, learned model returns `Spoof` → refuse;
//! - analytic passes, learned model returns `Uncertain` (low confidence)
//!   → refuse.
//!
//! Only `Live` from both stages proceeds. This module never silently widens
//! the trust boundary.
//!
//! ## Decoupling from `namtor-pad`
//!
//! [`AnalyticResult`] is defined locally rather than re-exported from
//! `namtor-pad` so this module compiles / clippy-clean independently of the
//! analytic PAD crate's evolution (e.g. calibration work in task 21). It is
//! a plain structural mirror: callers convert their `namtor_pad::PadVerdict`
//! into [`AnalyticResult`] at the boundary.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned by a learned PAD backend.
#[derive(Debug, Error)]
pub enum LearnedPadError {
    /// Model file not found at the requested path.
    #[error("learned PAD model not found: {0}")]
    NotFound(PathBuf),
    /// I/O error reading the model bytes.
    #[error("i/o error reading learned PAD model: {0}")]
    Io(#[from] std::io::Error),
    /// Backend-specific failure (ONNX parse, shape mismatch, …).
    #[error("learned PAD backend error: {0}")]
    Backend(String),
    /// Input differential had unexpected length / shape.
    #[error("learned PAD input shape mismatch: expected {expected}, got {got}")]
    Shape { expected: usize, got: usize },
}

/// Local mirror of the analytic PAD verdict.
///
/// Only the `live` flag drives the veto decision; the per-gate scores are
/// carried for audit/logging only and are not combined into a weighted term
/// (spec §6.6). Callers build this from `namtor_pad::PadVerdict` at the
/// boundary.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnalyticResult {
    /// `true` iff every analytic gate passed.
    pub live: bool,
    /// Energy-gate score in `[0,1]` (audit only, not used by the veto).
    pub energy_score: f32,
    /// Gradient-gate score in `[0,1]` (audit only).
    pub gradient_score: f32,
    /// Specular-gate score in `[0,1]` (audit only).
    pub specular_score: f32,
    /// Radial-falloff score in `[0,1]` (audit only).
    pub radial_score: f32,
}

impl AnalyticResult {
    /// Convenience: an analytic verdict with all gates passing.
    pub const fn live() -> Self {
        Self {
            live: true,
            energy_score: 1.0,
            gradient_score: 1.0,
            specular_score: 1.0,
            radial_score: 1.0,
        }
    }

    /// Convenience: an analytic verdict with the energy gate failing.
    pub const fn spoof() -> Self {
        Self {
            live: false,
            energy_score: 0.0,
            gradient_score: 1.0,
            specular_score: 1.0,
            radial_score: 1.0,
        }
    }
}

/// Tri-state verdict of the learned PAD model.
///
/// `Uncertain` is fail-closed: callers MUST treat it identically to `Spoof`.
/// It is reported separately so the audit log can distinguish "model refused"
/// from "model unavailable / low-confidence".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PadVerdict {
    /// Model is confident the differential is a live face.
    Live,
    /// Model is confident this is a presentation attack.
    Spoof,
    /// Model could not decide — missing, errored, or below the confidence
    /// threshold. Fail-closed: refuse.
    Uncertain,
}

impl PadVerdict {
    /// `true` only for [`PadVerdict::Live`]. Every other variant refuses.
    pub fn is_live(self) -> bool {
        matches!(self, PadVerdict::Live)
    }

    /// `true` if this verdict should refuse authentication. `Uncertain`
    /// refuses (fail-closed).
    pub fn refuses(self) -> bool {
        !self.is_live()
    }
}

/// Output of a single learned PAD inference.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PadResult {
    /// Posterior probability that the differential is a live face, in
    /// `[0.0, 1.0]`. `-1.0` if the model could not produce a score
    /// (missing/unavailable).
    pub live_probability: f32,
    /// Discrete verdict derived from `live_probability` and the configured
    /// thresholds.
    pub verdict: PadVerdict,
}

impl PadResult {
    /// Sentinel returned when the model is unavailable: probability unknown,
    /// verdict [`PadVerdict::Uncertain`] (fail-closed).
    pub const fn unavailable() -> Self {
        Self {
            live_probability: -1.0,
            verdict: PadVerdict::Uncertain,
        }
    }

    /// Build a `PadResult` from a raw live probability and a threshold pair.
    ///
    /// - `p >= live_min` → [`PadVerdict::Live`]
    /// - `p <= spoof_max` → [`PadVerdict::Spoof`]
    /// - otherwise → [`PadVerdict::Uncertain`] (fail-closed)
    ///
    /// `live_min` MUST be > `spoof_max`; if not, this returns `Uncertain`
    /// rather than panicking (defensive against misconfiguration, but the
    /// [`VetoPolicy`] constructor validates this up front).
    pub fn from_probability(p: f32, live_min: f32, spoof_max: f32) -> Self {
        if !(0.0..=1.0).contains(&p) || live_min <= spoof_max {
            return Self {
                live_probability: p.clamp(-1.0, 1.0),
                verdict: PadVerdict::Uncertain,
            };
        }
        let verdict = if p >= live_min {
            PadVerdict::Live
        } else if p <= spoof_max {
            PadVerdict::Spoof
        } else {
            PadVerdict::Uncertain
        };
        Self {
            live_probability: p,
            verdict,
        }
    }
}

/// Inference backend for the learned differential PAD model.
///
/// Implementations:
/// - [`MockLearnedPadBackend`] — deterministic, test-only.
/// - [`OnnxCpuLearnedPad`] — production CPU-only ONNX Runtime backend
///   (`onnx` feature, same seccomp+landlock-compatible CPU EP as face
///   recognition; no GPU EP is ever selected, spec §5.3).
///
/// Implementations must be fail-closed: any internal error returns
/// [`PadVerdict::Uncertain`] via [`PadResult::unavailable`], never panics.
pub trait LearnedPadBackend: Send + Sync {
    /// Load the model from `model_path`. Called once at worker start.
    fn load(model_path: &Path) -> Result<Self, LearnedPadError>
    where
        Self: Sized;

    /// Judge `image`, `w` by `h` pixel values, row-major. For the
    /// production backend that is the face crop [`face_crop`] makes, 112 by
    /// 112; anything else is a [`LearnedPadError::Shape`]. Returns a
    /// [`PadResult`].
    fn infer(&self, image: &[f32], w: u32, h: u32) -> Result<PadResult, LearnedPadError>;
}

/// Deterministic test-only [`LearnedPadBackend`].
///
/// Maps the mean of the differential to a live probability via a simple
/// affine transform, then thresholds. No model file is read; `load` succeeds
/// only if `model_path` exists (so fail-closed path is testable).
#[derive(Debug, Clone)]
pub struct MockLearnedPadBackend {
    live_min: f32,
    spoof_max: f32,
}

impl MockLearnedPadBackend {
    /// Construct with explicit thresholds.
    pub fn new(live_min: f32, spoof_max: f32) -> Self {
        Self {
            live_min,
            spoof_max,
        }
    }

    /// Default thresholds: `live_min = 0.7`, `spoof_max = 0.3`.
    pub fn default_thresholds() -> Self {
        Self::new(0.7, 0.3)
    }
}

impl LearnedPadBackend for MockLearnedPadBackend {
    fn load(model_path: &Path) -> Result<Self, LearnedPadError> {
        if !model_path.exists() {
            return Err(LearnedPadError::NotFound(model_path.to_path_buf()));
        }
        Ok(Self::default_thresholds())
    }

    fn infer(&self, differential: &[f32], _w: u32, _h: u32) -> Result<PadResult, LearnedPadError> {
        if differential.is_empty() {
            return Err(LearnedPadError::Shape {
                expected: 1,
                got: 0,
            });
        }
        let mean = differential.iter().copied().sum::<f32>() / differential.len() as f32;
        let p = (mean / 80.0).clamp(0.0, 1.0);
        Ok(PadResult::from_probability(
            p,
            self.live_min,
            self.spoof_max,
        ))
    }
}

// ── The face crop the learned model judges ──

/// Side of the square the learned model judges: FLIR's 112 by 112 input.
pub const LEARNED_PAD_INPUT: u32 = 112;

/// What the face square is scaled to before its middle is cut out.
const CROP_SCALED: usize = 128;

/// Grey that fills the part of the square the frame does not cover.
const CROP_FILL: u8 = 127;

/// The face as the learned liveness model judges it (#82).
///
/// Follows ModelScope's `FaceLivenessIrPipeline`, the pipeline FLIR was
/// trained for, step by step. The detector's box `(x, y, w, h)` becomes the
/// corners `(x, y)` and `(x + w, y + h)`, truncated to whole pixels. Each
/// side is pushed out by 16/112 of the box's size and clipped to the frame.
/// The region is made square by extending its shorter side about its
/// middle, clipped again, and centred on a square of 127 grey. That square
/// is scaled to 128 by 128 with bilinear interpolation (OpenCV's
/// `INTER_LINEAR`), and its middle 112 by 112 is returned, row-major, as
/// pixel values.
///
/// `frame` is the lit IR frame, `w` by `h`, 8 bits per pixel. A pixel the
/// frame does not have reads as the fill grey.
pub fn face_crop(frame: &[u8], w: u32, h: u32, face: (f32, f32, f32, f32)) -> Vec<f32> {
    let (fw, fh) = (i64::from(w), i64::from(h));
    let (x, y, bw, bh) = face;
    // `as` truncates towards zero, as ModelScope's `int()` does.
    let mut b = [x as i64, y as i64, (x + bw) as i64, (y + bh) as i64];
    let pad_x = (b[2] - b[0] + 1) * 16 / 112;
    let pad_y = (b[3] - b[1] + 1) * 16 / 112;
    b = [
        (b[0] - pad_x).max(0),
        (b[1] - pad_y).max(0),
        (b[2] + pad_x).min(fw - 1),
        (b[3] + pad_y).min(fh - 1),
    ];
    let (region_w, region_h) = (b[2] - b[0] + 1, b[3] - b[1] + 1);
    let side = if region_w > region_h {
        b[1] -= (region_w - region_h) / 2;
        b[3] = b[1] + region_w - 1;
        b[1] = b[1].max(0);
        b[3] = b[3].min(fh - 1);
        region_w
    } else {
        b[0] -= (region_h - region_w) / 2;
        b[2] = b[0] + region_h - 1;
        b[0] = b[0].max(0);
        b[2] = b[2].min(fw - 1);
        region_h
    }
    .max(1);

    let (copy_w, copy_h) = (b[2] - b[0] + 1, b[3] - b[1] + 1);
    let (left, top) = ((side - copy_w) / 2, (side - copy_h) / 2);
    let mut square = vec![CROP_FILL; (side * side) as usize];
    for row in 0..copy_h.max(0) {
        for col in 0..copy_w.max(0) {
            let (to_y, to_x) = (top + row, left + col);
            if !(0..side).contains(&to_y) || !(0..side).contains(&to_x) {
                continue;
            }
            let from = (b[1] + row) * fw + b[0] + col;
            square[(to_y * side + to_x) as usize] = usize::try_from(from)
                .ok()
                .and_then(|i| frame.get(i).copied())
                .unwrap_or(CROP_FILL);
        }
    }

    let scaled = resize_linear(&square, side as usize, CROP_SCALED);
    let cut = (CROP_SCALED - LEARNED_PAD_INPUT as usize) / 2;
    let mut crop = Vec::with_capacity((LEARNED_PAD_INPUT * LEARNED_PAD_INPUT) as usize);
    for row in cut..cut + LEARNED_PAD_INPUT as usize {
        for col in cut..cut + LEARNED_PAD_INPUT as usize {
            crop.push(f32::from(scaled[row * CROP_SCALED + col]));
        }
    }
    crop
}

/// OpenCV's `INTER_LINEAR` resize of a square grey image `n` by `n` to
/// `out` by `out`: each output pixel samples the source at its centre,
/// mapped back, between the four nearest pixels, clamped at the edges.
fn resize_linear(src: &[u8], n: usize, out: usize) -> Vec<u8> {
    let scale = n as f64 / out as f64;
    let sample = |d: usize| -> (usize, f64) {
        let f = (d as f64 + 0.5) * scale - 0.5;
        let floor = f.floor();
        if floor < 0.0 {
            (0, 0.0)
        } else if floor as usize >= n.saturating_sub(1) {
            (n.saturating_sub(1), 0.0)
        } else {
            (floor as usize, f - floor)
        }
    };
    let px = |y: usize, x: usize| f64::from(src[y * n + x]);
    let mut dst = Vec::with_capacity(out * out);
    for oy in 0..out {
        let (y0, ty) = sample(oy);
        let y1 = (y0 + 1).min(n - 1);
        for ox in 0..out {
            let (x0, tx) = sample(ox);
            let x1 = (x0 + 1).min(n - 1);
            let v = (1.0 - ty) * ((1.0 - tx) * px(y0, x0) + tx * px(y0, x1))
                + ty * ((1.0 - tx) * px(y1, x0) + tx * px(y1, x1));
            dst.push(v.round().clamp(0.0, 255.0) as u8);
        }
    }
    dst
}

// ── ONNX CPU backend (production, feature-gated) ──

#[cfg(feature = "onnx")]
mod onnx_backend {
    use std::path::Path;
    use std::sync::Mutex;

    use ort::session::builder::GraphOptimizationLevel;
    use ort::session::Session;
    use ort::value::Tensor;

    use super::{LearnedPadBackend, LearnedPadError, PadResult, VetoPolicy, LEARNED_PAD_INPUT};

    /// Production CPU-only ONNX Runtime backend for the learned PAD model.
    ///
    /// Uses the same `ort` crate / CPU Execution Provider as `OnnxCpu` for
    /// face recognition — no GPU EP is ever selected (spec §5.3). The model
    /// is FLIR: a 3-channel 112 by 112 face crop in, two logits out (class
    /// 0 = fake, class 1 = live).
    ///
    /// `Session` is behind a `Mutex` because `ort::Session::run` takes
    /// `&mut self` while the trait exposes `&self`.
    pub struct OnnxCpuLearnedPad {
        session: Mutex<Session>,
        live_min: f32,
        spoof_max: f32,
    }

    impl OnnxCpuLearnedPad {
        pub fn with_thresholds(
            model_path: &Path,
            live_min: f32,
            spoof_max: f32,
        ) -> Result<Self, LearnedPadError> {
            if !model_path.exists() {
                return Err(LearnedPadError::NotFound(model_path.to_path_buf()));
            }
            let bytes = std::fs::read(model_path).map_err(LearnedPadError::Io)?;
            let session = Session::builder()
                .map_err(|e| LearnedPadError::Backend(format!("ort builder: {e}")))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| LearnedPadError::Backend(format!("opt level: {e}")))?
                .with_intra_threads(1)
                .map_err(|e| LearnedPadError::Backend(format!("intra threads: {e}")))?
                .commit_from_memory(&bytes)
                .map_err(|e| LearnedPadError::Backend(format!("commit: {e}")))?;
            Ok(Self {
                session: Mutex::new(session),
                live_min,
                spoof_max,
            })
        }
    }

    impl LearnedPadBackend for OnnxCpuLearnedPad {
        fn load(model_path: &Path) -> Result<Self, LearnedPadError> {
            let policy = VetoPolicy::default();
            Self::with_thresholds(model_path, policy.live_min, policy.spoof_max)
        }

        fn infer(&self, image: &[f32], w: u32, h: u32) -> Result<PadResult, LearnedPadError> {
            if image.is_empty() {
                return Err(LearnedPadError::Shape {
                    expected: 1,
                    got: 0,
                });
            }
            let side = LEARNED_PAD_INPUT as usize;
            if w as usize != side || h as usize != side || image.len() != side * side {
                return Err(LearnedPadError::Shape {
                    expected: side * side,
                    got: image.len(),
                });
            }
            let input = model_input(image);
            let mut session = self
                .session
                .lock()
                .map_err(|e| LearnedPadError::Backend(format!("session lock: {e}")))?;
            let input_name = session
                .inputs()
                .first()
                .map(|i| i.name().to_string())
                .ok_or_else(|| LearnedPadError::Backend("model has no inputs".into()))?;
            let output_name = session
                .outputs()
                .first()
                .map(|o| o.name().to_string())
                .ok_or_else(|| LearnedPadError::Backend("model has no outputs".into()))?;
            let shape = [1i64, 3, side as i64, side as i64];
            let tensor = Tensor::from_array((shape.as_slice(), input))
                .map_err(|e| LearnedPadError::Backend(format!("tensor: {e}")))?;
            let outputs = session
                .run(ort::inputs![input_name.as_str() => tensor])
                .map_err(|e| LearnedPadError::Backend(format!("run: {e}")))?;
            let out = outputs
                .get(output_name.as_str())
                .ok_or_else(|| LearnedPadError::Backend("model produced no named output".into()))?;
            let view = out
                .try_extract_array::<f32>()
                .map_err(|e| LearnedPadError::Backend(format!("extract: {e}")))?;
            let logits: Vec<f32> = view.iter().cloned().collect();
            if logits.len() < 2 {
                return Err(LearnedPadError::Backend(format!(
                    "expected ≥2 logits, got {}",
                    logits.len()
                )));
            }
            let live_prob = softmax_live_probability(&logits);
            Ok(PadResult::from_probability(
                live_prob,
                self.live_min,
                self.spoof_max,
            ))
        }
    }

    /// The face crop as FLIR takes it: the grey crop repeated as three
    /// planes (the model was trained on 3-channel images of grey IR frames),
    /// each pixel mapped to `(v − 127.5) / 128`.
    pub(super) fn model_input(crop: &[f32]) -> Vec<f32> {
        let plane: Vec<f32> = crop.iter().map(|&v| (v - 127.5) * 0.0078125).collect();
        let mut input = Vec::with_capacity(3 * plane.len());
        for _ in 0..3 {
            input.extend_from_slice(&plane);
        }
        input
    }

    /// The probability of class 1, live. ModelScope reports `1 − out[1]`
    /// of the softmax as the probability of a fake.
    pub(super) fn softmax_live_probability(logits: &[f32]) -> f32 {
        let max_logit = logits.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        let exps: Vec<f32> = logits.iter().map(|&l| (l - max_logit).exp()).collect();
        let sum: f32 = exps.iter().sum();
        if sum <= 0.0 {
            return 0.0;
        }
        exps.get(1).copied().unwrap_or(0.0) / sum
    }
}

#[cfg(feature = "onnx")]
pub use onnx_backend::OnnxCpuLearnedPad;

/// Configuration for the two-stage PAD veto policy.
///
/// Encodes spec §6.4 + §6.6: **analytic gates run first**, the learned model
/// runs **only if the analytic gates pass**, and the combined verdict is
/// fail-closed (`Uncertain` ⇒ refuse).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VetoPolicy {
    /// Minimum learned live probability to accept. `p >= live_min` ⇒ `Live`.
    pub live_min: f32,
    /// Maximum learned live probability still considered a spoof.
    /// `p <= spoof_max` ⇒ `Spoof`. The band `(spoof_max, live_min)` is
    /// `Uncertain` and refuses (fail-closed).
    pub spoof_max: f32,
    /// If `true`, the learned model is bypassed entirely and only the
    /// analytic gates decide. Used during rollout / when the model is
    /// untrusted. The analytic veto alone still applies.
    pub learned_disabled: bool,
}

/// The thresholds for FLIR (#82), on its live probability.
///
/// A pair is live only when the model is sure: P(live) at least 0.9, that
/// is P(fake) at most 0.1. From P(fake) 0.5 on it is a spoof, and between
/// the two it is undecided, which refuses the pair (fail-closed). They come
/// from the model's published behaviour on 850 nm active-NIR faces (irlume's
/// measurement over 3,940 faces of 197 people: P(fake) 99th percentile
/// 0.0085; printed banners about 0.999), not from any one camera. The bar is
/// high because a single live pair in an attempt is enough to unlock.
impl Default for VetoPolicy {
    fn default() -> Self {
        Self {
            live_min: 0.9,
            spoof_max: 0.5,
            learned_disabled: false,
        }
    }
}

impl VetoPolicy {
    /// Validate the policy. `live_min` must be > `spoof_max`, both in `[0,1]`.
    pub fn validate(&self) -> Result<(), LearnedPadError> {
        if !(0.0..=1.0).contains(&self.live_min) || !(0.0..=1.0).contains(&self.spoof_max) {
            return Err(LearnedPadError::Backend(format!(
                "veto policy thresholds out of [0,1]: live_min={}, spoof_max={}",
                self.live_min, self.spoof_max
            )));
        }
        if self.live_min <= self.spoof_max {
            return Err(LearnedPadError::Backend(format!(
                "veto policy live_min ({}) must exceed spoof_max ({})",
                self.live_min, self.spoof_max
            )));
        }
        Ok(())
    }
}

/// Final combined verdict of the two-stage PAD pipeline.
///
/// Only [`FinalVerdict::Live`] proceeds to face matching. Every other
/// variant refuses authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinalVerdict {
    /// Both stages passed: analytic live AND learned live (or learned
    /// disabled and analytic live).
    Live,
    /// Analytic gates refused.
    AnalyticSpoof,
    /// Analytic passed, learned model refused (Spoof).
    LearnedSpoof,
    /// Analytic passed, learned model unavailable / uncertain → fail-closed.
    FailClosed,
}

impl FinalVerdict {
    /// `true` only for [`FinalVerdict::Live`].
    pub fn is_live(self) -> bool {
        matches!(self, FinalVerdict::Live)
    }

    /// `true` if this verdict should refuse authentication.
    pub fn refuses(self) -> bool {
        !self.is_live()
    }
}

/// Evaluate the two-stage veto.
///
/// Order (spec §6.4 + §6.6):
/// 1. If the analytic verdict has any failing gate (`!analytic.live`),
///    return [`FinalVerdict::AnalyticSpoof`] immediately — the learned
///    model is **not** run.
/// 2. If [`VetoPolicy::learned_disabled`], return [`FinalVerdict::Live`]
///    (analytic alone passed).
/// 3. Otherwise apply the learned `PadResult`:
///    - [`PadVerdict::Live`] → [`FinalVerdict::Live`]
///    - [`PadVerdict::Spoof`] → [`FinalVerdict::LearnedSpoof`]
///    - [`PadVerdict::Uncertain`] → [`FinalVerdict::FailClosed`]
///
/// This function is pure and side-effect free; it is the single decision
/// point that callers must use. The analytic result already encodes its own
/// gate verdict; the learned `PadResult` is computed by the caller via
/// [`LearnedPadBackend::infer`].
pub fn evaluate(
    analytic: &AnalyticResult,
    learned: &PadResult,
    policy: &VetoPolicy,
) -> FinalVerdict {
    // Stage 1: analytic veto.
    if !analytic.live {
        return FinalVerdict::AnalyticSpoof;
    }
    // Stage 2: optional learned bypass.
    if policy.learned_disabled {
        return FinalVerdict::Live;
    }
    // Stage 3: learned verdict.
    match learned.verdict {
        PadVerdict::Live => FinalVerdict::Live,
        PadVerdict::Spoof => FinalVerdict::LearnedSpoof,
        PadVerdict::Uncertain => FinalVerdict::FailClosed,
    }
}

#[cfg(test)]
mod tests {
    //! Eight tests covering the veto policy decision matrix and fail-closed
    //! semantics. All tests use [`MockLearnedPadBackend`] — no ONNX Runtime,
    //! no model weights, no biometric data.

    use super::*;

    fn policy() -> VetoPolicy {
        VetoPolicy::default()
    }

    fn backend() -> MockLearnedPadBackend {
        MockLearnedPadBackend::default_thresholds()
    }

    fn learned_live() -> PadResult {
        PadResult {
            live_probability: 0.95,
            verdict: PadVerdict::Live,
        }
    }

    fn learned_spoof() -> PadResult {
        PadResult {
            live_probability: 0.1,
            verdict: PadVerdict::Spoof,
        }
    }

    fn learned_uncertain() -> PadResult {
        PadResult::unavailable()
    }

    // 1. Analytic spoof short-circuits: learned model verdict is ignored.
    #[test]
    fn test_analytic_spoof_vetoes_regardless_of_learned() {
        let p = policy();
        let _ = backend();
        let v = evaluate(&AnalyticResult::spoof(), &learned_live(), &p);
        assert_eq!(v, FinalVerdict::AnalyticSpoof);
        assert!(v.refuses());
    }

    // 2. Analytic live + learned live ⇒ FinalVerdict::Live.
    #[test]
    fn test_both_live_proceeds() {
        let p = policy();
        let _ = backend();
        let v = evaluate(&AnalyticResult::live(), &learned_live(), &p);
        assert_eq!(v, FinalVerdict::Live);
        assert!(v.is_live());
    }

    // 3. Analytic live + learned spoof ⇒ LearnedSpoof (refuse).
    #[test]
    fn test_learned_spoof_after_analytic_live_refuses() {
        let p = policy();
        let _ = backend();
        let v = evaluate(&AnalyticResult::live(), &learned_spoof(), &p);
        assert_eq!(v, FinalVerdict::LearnedSpoof);
        assert!(v.refuses());
    }

    // 4. Analytic live + learned uncertain ⇒ FailClosed (fail-closed refuse).
    #[test]
    fn test_learned_uncertain_is_fail_closed() {
        let p = policy();
        let _ = backend();
        let v = evaluate(&AnalyticResult::live(), &learned_uncertain(), &p);
        assert_eq!(v, FinalVerdict::FailClosed);
        assert!(v.refuses());
    }

    // 5. learned_disabled bypasses the learned model: analytic live ⇒ Live.
    #[test]
    fn test_learned_disabled_uses_analytic_only() {
        let p = VetoPolicy {
            learned_disabled: true,
            ..policy()
        };
        let _ = backend();
        let v = evaluate(&AnalyticResult::live(), &learned_spoof(), &p);
        assert_eq!(v, FinalVerdict::Live);
    }

    // 6. learned_disabled does NOT bypass the analytic veto.
    #[test]
    fn test_learned_disabled_still_respects_analytic_veto() {
        let p = VetoPolicy {
            learned_disabled: true,
            ..policy()
        };
        let _ = backend();
        let v = evaluate(&AnalyticResult::spoof(), &learned_live(), &p);
        assert_eq!(v, FinalVerdict::AnalyticSpoof);
    }

    // 7. Mock backend maps a strong-positive differential to Live.
    #[test]
    fn test_mock_backend_live_differential() {
        let b = backend();
        let diff = vec![80.0_f32; 64 * 64];
        let r = b.infer(&diff, 64, 64).expect("infer");
        assert!(
            r.verdict.is_live(),
            "verdict={:?} p={}",
            r.verdict,
            r.live_probability
        );
    }

    // 8. Mock backend maps a near-zero differential to Spoof.
    #[test]
    fn test_mock_backend_spoof_differential() {
        let b = backend();
        let diff = vec![0.0_f32; 64 * 64];
        let r = b.infer(&diff, 64, 64).expect("infer");
        assert!(r.verdict.refuses(), "verdict={:?}", r.verdict);
    }

    // 9. VetoPolicy::validate rejects live_min <= spoof_max.
    #[test]
    fn test_policy_validate_rejects_inverted_thresholds() {
        let bad = VetoPolicy {
            live_min: 0.3,
            spoof_max: 0.7,
            learned_disabled: false,
        };
        assert!(bad.validate().is_err());
    }

    // 10. PadResult::from_probability places the band as Uncertain.
    #[test]
    fn test_pad_result_band_is_uncertain() {
        let r = PadResult::from_probability(0.5, 0.7, 0.3);
        assert_eq!(r.verdict, PadVerdict::Uncertain);
        let r_live = PadResult::from_probability(0.9, 0.7, 0.3);
        assert_eq!(r_live.verdict, PadVerdict::Live);
        let r_spoof = PadResult::from_probability(0.1, 0.7, 0.3);
        assert_eq!(r_spoof.verdict, PadVerdict::Spoof);
    }

    // 11. Missing model file → NotFound, never panic.
    #[test]
    fn test_load_missing_model_is_not_found() {
        let p = Path::new("/nonexistent/namtor/does/not/exist.onnx");
        let r = MockLearnedPadBackend::load(p);
        assert!(matches!(r, Err(LearnedPadError::NotFound(_))));
    }

    // 12. Empty differential input ⇒ Shape error (not panic, not Uncertain).
    #[test]
    fn test_empty_differential_is_shape_error() {
        let b = backend();
        let r = b.infer(&[], 0, 0);
        assert!(matches!(r, Err(LearnedPadError::Shape { .. })));
    }

    // 13. PadResult::unavailable is Uncertain and refuses.
    #[test]
    fn test_unavailable_is_uncertain_and_refuses() {
        let u = PadResult::unavailable();
        assert_eq!(u.verdict, PadVerdict::Uncertain);
        assert!(u.verdict.refuses());
        assert!(!u.verdict.is_live());
        assert_eq!(u.live_probability, -1.0);
    }

    // ── The face crop the learned model judges (FLIR's input, #82) ──

    /// ModelScope pads the face box by 16/112 of its size on every side,
    /// squares the region by extending its shorter side (stopping where the
    /// frame ends), fills what is missing with 127 grey, scales the square to
    /// 128 and cuts out the middle 112. A 64 by 32 frame is too low for the
    /// square around this face: grey above it and below.
    #[test]
    fn a_face_crop_squares_the_padded_box_with_grey_where_the_frame_ends() {
        let frame = vec![200u8; 64 * 32];

        let crop = face_crop(&frame, 64, 32, (16.0, 0.0, 32.0, 32.0));

        assert_eq!(crop.len(), (LEARNED_PAD_INPUT * LEARNED_PAD_INPUT) as usize);
        let at = |row: usize, col: usize| crop[row * 112 + col];
        for col in [0, 56, 111] {
            assert_eq!(at(0, col), 127.0, "top, column {col}");
            assert_eq!(at(56, col), 200.0, "middle, column {col}");
            assert_eq!(at(111, col), 127.0, "bottom, column {col}");
        }
    }

    /// The crop is cut where the face is, from the frame it is given.
    #[test]
    fn a_face_crop_is_centred_on_the_face() {
        // Brightness rises by one step every three columns.
        let (w, h) = (640u32, 360u32);
        let frame: Vec<u8> = (0..w * h).map(|i| ((i % w) / 3) as u8).collect();

        let crop = face_crop(&frame, w, h, (300.0, 100.0, 112.0, 112.0));

        // The box's middle column is x = 356, where the frame reads 118.67.
        let middle = crop[56 * 112 + 56];
        assert!((middle - 118.67).abs() <= 1.5, "middle {middle}");
    }

    /// A face reaching past the frame's corner still gives a whole input.
    #[test]
    fn a_face_partly_outside_the_frame_gives_a_whole_crop() {
        let frame = vec![90u8; 640 * 360];

        let crop = face_crop(&frame, 640, 360, (-20.0, -30.0, 80.0, 90.0));

        assert_eq!(crop.len(), 112 * 112);
        assert_eq!(crop[56 * 112 + 56], 90.0);
    }

    /// #82: the default policy passes a pair only when the model is sure the
    /// face is live (FLIR's P(fake) at most 0.1), calls it a spoof from
    /// P(fake) 0.5 on, and leaves what lies between undecided.
    #[test]
    fn the_default_policy_passes_only_a_confident_live_face() {
        let p = VetoPolicy::default();
        assert!(p.validate().is_ok());
        let verdict = |live| PadResult::from_probability(live, p.live_min, p.spoof_max).verdict;

        assert_eq!(verdict(0.95), PadVerdict::Live);
        assert_eq!(verdict(0.7), PadVerdict::Uncertain);
        assert_eq!(verdict(0.4), PadVerdict::Spoof);
    }

    // ── ONNX backend tests (require the `onnx` feature) ──

    #[cfg(feature = "onnx")]
    mod onnx_tests {
        use super::*;

        fn fixture_path() -> std::path::PathBuf {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("fixtures")
                .join("onnx")
                .join("identity.onnx")
        }

        // 14. OnnxCpuLearnedPad load with missing model → error, not panic.
        #[test]
        fn onnx_load_missing_model_errors() {
            let p = Path::new("/nonexistent/namtor/pad.onnx");
            let r = OnnxCpuLearnedPad::load(p);
            assert!(r.is_err());
        }

        // 15. OnnxCpuLearnedPad infer with empty differential → Shape error
        //     (returns before the session is touched, so any valid ONNX
        //     fixture suffices for the load step).
        #[test]
        fn onnx_empty_differential_is_shape_error() {
            let path = fixture_path();
            if !path.exists() {
                return;
            }
            let backend = OnnxCpuLearnedPad::load(&path).expect("load");
            let r = backend.infer(&[], 0, 0);
            assert!(matches!(r, Err(LearnedPadError::Shape { .. })));
        }

        // FLIR's classes are (fake, live): the live probability is the
        // second softmax output (ModelScope reports 1 − out[1] as P(fake)).
        #[test]
        fn the_live_probability_is_the_second_class() {
            let live = onnx_backend::softmax_live_probability(&[-10.0, 10.0]);
            assert!((live - 1.0).abs() < 1e-5, "live={live}");
            let fake = onnx_backend::softmax_live_probability(&[10.0, -10.0]);
            assert!(fake < 1e-5, "fake={fake}");
            let even = onnx_backend::softmax_live_probability(&[1.0, 1.0]);
            assert!((even - 0.5).abs() < 1e-5, "even={even}");
        }

        // The grey crop becomes three equal planes, each pixel mapped to
        // (v − 127.5) / 128, as ModelScope prepares it.
        #[test]
        fn the_crop_is_given_to_the_model_as_three_normalised_planes() {
            let mut crop = vec![0.0f32; 112 * 112];
            crop[0] = 255.0;

            let input = onnx_backend::model_input(&crop);

            assert_eq!(input.len(), 3 * 112 * 112);
            for plane in 0..3 {
                assert_eq!(input[plane * 112 * 112], 0.99609375, "plane {plane}");
                assert_eq!(input[plane * 112 * 112 + 1], -0.99609375, "plane {plane}");
            }
        }

        // Anything but the 112 by 112 face crop is refused before the model
        // runs: a whole frame or another model's input size is a caller bug.
        #[test]
        fn an_input_that_is_not_the_face_crop_is_a_shape_error() {
            let path = fixture_path();
            if !path.exists() {
                return;
            }
            let backend = OnnxCpuLearnedPad::load(&path).expect("load");

            let r = backend.infer(&vec![0.0; 80 * 80], 80, 80);

            assert!(
                matches!(
                    r,
                    Err(LearnedPadError::Shape {
                        expected: 12544,
                        got: 6400
                    })
                ),
                "{r:?}"
            );
        }

        // 22. CPU-only provider: OnnxCpuLearnedPad constructs its session
        //     with `with_intra_threads(1)` and no GPU EP registration. The
        //     session builder uses only the CPU EP (the ort default). This
        //     test verifies the session loads on a CPU-only machine — if a
        //     GPU EP were required, construction would fail. The hw-gated
        //     real-model test below exercises the full CPU inference path.
        #[test]
        fn onnx_backend_uses_cpu_only_provider() {
            let path = fixture_path();
            if !path.exists() {
                return;
            }
            let backend = OnnxCpuLearnedPad::load(&path).expect("load");
            // Session constructed successfully on CPU → CPU EP is the provider.
            let _ = backend;
        }

        fn bundled_pad_model() -> std::path::PathBuf {
            std::env::var_os("NAMTOR_MODELS_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../../var/lib/namtor/models")
                })
                .join("flir_liveness.onnx")
        }

        // HW-gated: the shipped FLIR model loads, takes the face crop and
        // answers with a probability.
        #[test]
        #[ignore = "requires the bundled liveness model; run with NAMTOR_HW_TEST=1"]
        fn the_shipped_liveness_model_judges_a_face_crop() {
            if std::env::var("NAMTOR_HW_TEST").as_deref() != Ok("1") {
                eprintln!("skipping — set NAMTOR_HW_TEST=1 to run");
                return;
            }
            let backend = OnnxCpuLearnedPad::load(&bundled_pad_model()).expect("load the model");
            let result = backend
                .infer(&vec![127.0_f32; 112 * 112], 112, 112)
                .expect("infer");
            assert!(
                (0.0..=1.0).contains(&result.live_probability),
                "p={}",
                result.live_probability
            );
        }
    }
}
