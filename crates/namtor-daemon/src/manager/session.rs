// SPDX-License-Identifier: GPL-3.0-only
//! Enrollment capture session: bounded reservoir + selection by head turn +
//! zeroize-on-drop (spec §6.6 Tier 1, plan task 11).
//!
//! [`EnrollmentCapture`] is the per-session state held by
//! [`crate::dbus::ManagerService`] while an enrollment is live. It owns a
//! pull-based [`CaptureSource`] and an [`EmbedSource`] that turns a captured
//! frame into a coarse-quality embedding candidate. Candidates accumulate in a
//! fixed-size reservoir that is kept balanced over five head turns (far left
//! to far right, by yaw); once full, a candidate takes the place of the worst
//! frame of its own turn, or of the most frequent one. "Variety" here is how
//! many of those turns the kept frames cover. It is not a distance between
//! embeddings, which are built to be alike for one person from every angle.
//! At [`EnrollmentCapture::finish`] the reservoir is reduced to the template
//! set that is stored, half of it frontal and the rest one per turn (see
//! [`select_gallery`]), and every held raw buffer is zeroized.
//!
//! Privacy: the values that cross out of this module are coarse —
//! [`ProgressSnapshot`] carries a frame counter, a [`QualityLabel`], and an
//! integer coverage percent. No embedding, score, threshold, or raw pixel
//! buffer is returned or logged. The one exception is the [`PreviewFrame`]
//! (issue #47): a small grey copy of the frame being measured, for the person
//! enrolling to centre themselves by, held only while the session captures.
//
// allow: SIZE_OK — single cohesive enrollment-capture concept (reservoir +
// gallery selection + embed abstraction + zeroize). Splitting would
// fragment one state machine across files; the gallery selector and cosine
// helper are integral to finish(), not reusable elsewhere.

use std::sync::{Arc, Mutex, MutexGuard};

use namtor_capture::frame::{Frame, PixFmt};
use namtor_capture::source::{CaptureError, CaptureSource};
use namtor_recog::FrameMetrics;
use namtor_store::template::Template;
use zeroize::Zeroize;

use crate::dbus::{ApiError, QualityLabel};
use crate::manager::observation::{
    self, pose_bin, CaptureObservation, Guidance, POSE_BINS, POSE_FRONT_BIN,
};

/// Default reservoir bound. Bounds memory for multi-frame capture sessions
/// while giving the gallery selection a wide pool of every head turn.
pub const DEFAULT_MAX_RESERVOIR: usize = 100;

/// Maximum frames [`EnrollmentCapture::pump_until_exhausted`] will pull in a
/// single commit-driven drain. Guards against an unbounded live source.
const PUMP_BUDGET: usize = 512;

/// Number of templates stored from the finished reservoir.
const SELECT_N: usize = 8;

/// Of those, how many each head turn other than the front is given. The
/// front has the rest: with one for each of four turns, half of the gallery
/// looks at the camera, which is how the person will mostly be seen at
/// authentication.
const GALLERY_PER_SIDE_TURN: usize = 1;

/// Minimum candidates required to produce a template set. Below this,
/// [`EnrollmentCapture::finish`] writes an empty template list rather than
/// a degenerate gallery.
const MIN_CANDIDATES: usize = 3;

/// Kept frames of one head turn that make it count in full towards "angle
/// variety". Fewer when the reservoir is too small to hold that many of each.
/// The turns themselves are laid out in [`observation`], beside the range of
/// yaw the guidance accepts.
const POSE_BIN_TARGET: usize = 8;

/// A single captured candidate held in the reservoir.
struct Candidate {
    embedding: Vec<f32>,
    /// The frame's real per-frame measurements, kept so the review screen can
    /// aggregate the same signals the capture screen showed live.
    metrics: FrameMetrics,
    /// Coarse 0-100 capture quality, derived once from [`Self::metrics`] via
    /// [`quality_percent_of`]. Cached because it drives reservoir eviction on
    /// every offer.
    quality: u8,
    raw_frame: Vec<u8>,
}

impl Candidate {
    fn new(embedding: Vec<f32>, metrics: FrameMetrics, raw_frame: Vec<u8>) -> Self {
        Self {
            embedding,
            quality: quality_percent_of(&metrics),
            metrics,
            raw_frame,
        }
    }

    fn score(&self) -> u8 {
        self.quality
    }

    fn pose_bin(&self) -> usize {
        pose_bin(self.metrics.yaw_deg)
    }
}

/// Coarse 0-100 capture quality for one frame's measurements. `diversity` is
/// deliberately 0: [`observation::compute_quality_percent`] does not read
/// the variety (`embedding_spread`), and a per-frame quality must not depend
/// on which other frames happen to be retained.
pub(crate) fn quality_percent_of(m: &FrameMetrics) -> u8 {
    observation::compute_quality_percent(&observation::observation_from(m, 0)).min(100) as u8
}

/// Coarse progress snapshot for the `EnrollmentProgress` signal. Carries no
/// biometric material — only a counter, a quality bucket, and an integer
/// coverage percent.
///
/// `Eq` is deliberately absent: [`Self::metrics`] carries `f32` measurements.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgressSnapshot {
    /// Frames pulled from the capture source and structurally validated far
    /// enough to be judged. Monotonic.
    pub frames_captured: u32,
    pub quality: QualityLabel,
    /// Reservoir FILL percent (retained candidates / reservoir capacity). This
    /// is NOT diversity — see [`EnrollmentCapture::diversity_percent`].
    pub coverage_percent: u32,
    /// Frames admitted to the reservoir, counting those that evicted a worse
    /// candidate. Monotonic; NOT the reservoir length, which is capped at
    /// `max_reservoir`.
    pub frames_accepted: u32,
    /// Total declined frames: the sum of the four per-reason counters below.
    /// `frames_captured == frames_accepted + frames_rejected` always holds.
    pub frames_rejected: u32,
    /// Declined because no face was detected in the frame.
    pub rejected_no_face: u32,
    /// Declined because the reservoir was full and the candidate did not beat
    /// the worst retained one.
    pub rejected_below_floor: u32,
    /// Declined because the frame failed structural validation (torn or
    /// malformed buffer).
    pub rejected_torn: u32,
    /// Declined because the embedder itself failed on the frame.
    pub rejected_embed_error: u32,
    /// The measurements of the most recently judged frame, or `None` before
    /// the first frame has been embedded. This is what the live guidance is
    /// derived from — the capture screen advises about the frame in front of
    /// the camera right now, not about the retained average.
    ///
    /// Daemon-internal. It never crosses D-Bus: `GuidanceProgress` is the
    /// only projection that does, and it carries bounded percentages only.
    pub metrics: Option<FrameMetrics>,
}

/// Lifecycle phase of an [`EnrollmentCapture`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePhase {
    Capturing,
    /// Capture paused; the bounded reservoir is retained for review/resume.
    /// Transition here via [`EnrollmentCapture::stop`]; leave via
    /// [`EnrollmentCapture::resume`] or [`EnrollmentCapture::finish`].
    Stopped,
    Finished,
    Cancelled,
}

/// Privacy-safe frozen summary of a stopped enrollment session (plan task 4).
/// Returned by [`EnrollmentCapture::review_snapshot`] when the session is in
/// the [`Stopped`](CapturePhase::Stopped) phase. Carries only bounded
/// percentages, a readiness flag, a frame counter, and a snake_case guidance
/// string — no embeddings, raw frames, thresholds, or match scores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSnapshot {
    /// `true` when the reservoir holds at least [`MIN_CANDIDATES`] candidates.
    pub ready_to_save: bool,
    /// 0-100 aggregate capture-suitability percent (NOT authentication accuracy).
    pub quality_percent: u32,
    /// 0-100 "angle variety": how many of the head turns the kept frames
    /// cover ([`EnrollmentCapture::diversity_percent`]).
    pub diversity_percent: u32,
    /// Frames admitted to the reservoir over the whole session, counting
    /// those that evicted a worse candidate. Monotonic, and the SAME quantity
    /// the capture screen shows as `frames_accepted` — it is deliberately not
    /// the reservoir length, which is capped at `max_reservoir`.
    pub frames_accepted: u32,
    /// Snake_case guidance enum value (mapped client-side from the
    /// [`Guidance`] enum, see [`guidance_to_snake_case`]).
    pub guidance: String,
}

/// Why a stopped session could not take up capturing again
/// ([`EnrollmentCapture::resume`]).
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    /// Somebody else has the camera at the moment: an authentication,
    /// another program. The session is as it was, stopped with what it has
    /// gathered, and the same resume can succeed a moment later.
    ///
    /// Kept apart from every other refusal so that it can reach the client
    /// under its own name, `org.namtor.Error.CameraBusy`, as a start that is
    /// refused for the same reason does.
    #[error("camera is busy: {0}")]
    CameraBusy(String),
    /// Any other refusal.
    #[error(transparent)]
    Refused(#[from] ApiError),
}

/// Result of [`EnrollmentCapture::finish`]: the template set ready for the
/// store, chosen by head turn, and a scalar quality for the review label.
#[derive(Debug, Clone)]
pub struct FinishedCapture {
    pub templates: Vec<Template>,
    pub quality_scalar: f32,
}

/// Abstraction over "frame → embedding + coarse quality". Decouples the
/// enrollment session from the recognition pipeline so tests can run without
/// ONNX model weights. Production wraps [`namtor_recog::pipeline::RecognitionPipeline`].
pub trait EmbedSource: Send {
    /// Embed a captured frame. Returns `Ok(None)` when no face was detected
    /// (a counted rejection, see [`ProgressSnapshot::rejected_no_face`]);
    /// `Ok(Some((embedding, metrics)))` on success.
    ///
    /// The full [`FrameMetrics`] is returned rather than a single quality
    /// byte because the guidance ladder needs the measurements to be
    /// independent: collapsing them into one scalar is what made six of the
    /// nine [`Guidance`] variants unreachable.
    fn embed(&mut self, frame: &Frame) -> Result<Option<(Vec<f32>, FrameMetrics)>, ApiError>;
}

/// Deterministic mock embedder for tests. Produces a stable pseudo-embedding
/// from the frame bytes (LCG, like `namtor_worker::MockBackend`) and a
/// synthetic [`FrameMetrics`]. No model file is read.
///
/// This is a test double, not a simulator. The pixel-derived terms
/// (`detection_confidence`, `blur`, `illumination`) all track mean luminance
/// because a synthetic uniform fill carries no other signal to derive them
/// from — inventing a fake gradient would be a different fabrication from the
/// one task 3.5 removed, not an improvement. The geometric terms are fixed at
/// the values a well-framed frontal face produces.
///
/// To drive a *specific* guidance branch, use [`Self::with_metrics`], which
/// returns exactly the metrics it was given for every frame. The coverage
/// test `mock_embed_source_can_drive_every_guidance_variant` uses it to walk
/// all nine variants through a real capture session.
pub struct MockEmbedSource {
    dim: usize,
    fixed: Option<FrameMetrics>,
}

impl MockEmbedSource {
    pub fn new(dim: usize) -> Self {
        Self {
            dim: dim.max(1),
            fixed: None,
        }
    }

    /// Return `metrics` verbatim for every embedded frame. The embedding is
    /// still derived from the frame bytes.
    pub fn with_metrics(dim: usize, metrics: FrameMetrics) -> Self {
        Self {
            dim: dim.max(1),
            fixed: Some(metrics),
        }
    }

    /// The synthetic metrics this mock reports for a frame whose mean
    /// luminance maps to `band` (`0.0..=1.0`): a well-framed, frontal,
    /// unclipped face whose pixel-derived terms all sit at `band`. Exposed so
    /// other test doubles can produce metrics consistent with this one.
    pub fn nominal_metrics(band: f32) -> FrameMetrics {
        let band = band.clamp(0.0, 1.0);
        FrameMetrics {
            detection_confidence: band,
            blur: band,
            illumination: band,
            yaw_deg: 0.0,
            roll_deg: 0.0,
            face_fraction: 0.20,
            landmark_spread: 0.40,
            saturated_fraction: 0.0,
        }
    }

    /// Mean-luminance band, peaked at 130 of 255 — the same curve the mock
    /// has always used for its coarse quality.
    fn luminance_band(data: &[u8]) -> f32 {
        if data.is_empty() {
            return 0.0;
        }
        let mean: f32 = data.iter().map(|&b| b as f32).sum::<f32>() / data.len() as f32;
        (1.0 - ((mean - 130.0).abs() / 130.0)).clamp(0.0, 1.0)
    }
}

impl EmbedSource for MockEmbedSource {
    fn embed(&mut self, frame: &Frame) -> Result<Option<(Vec<f32>, FrameMetrics)>, ApiError> {
        if frame.data.is_empty() {
            return Ok(None);
        }
        // LCG seeded by frame bytes — identical frames → identical embeddings.
        let mut state: u32 = 0x42;
        for &b in &frame.data {
            state = state.wrapping_mul(31).wrapping_add(b as u32);
        }
        let mut embedding = Vec::with_capacity(self.dim);
        for _ in 0..self.dim {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            embedding.push((state as f32 / u32::MAX as f32) * 2.0 - 1.0);
        }
        if let Some(m) = self.fixed {
            return Ok(Some((embedding, m)));
        }
        let metrics = Self::nominal_metrics(Self::luminance_band(&frame.data));
        Ok(Some((embedding, metrics)))
    }
}

/// Per-uid enrollment capture session. Owns the capture source, the embedder,
/// and the candidate reservoir. Zeroizes every held raw buffer on drop, and
/// the preview with them.
pub struct EnrollmentCapture {
    target_uid: u32,
    peer_uid: u32,
    peer_bus_name: String,
    name: String,
    capture: Option<Box<dyn CaptureSource>>,
    embed: Option<Box<dyn EmbedSource>>,
    reservoir: Vec<Candidate>,
    max_reservoir: usize,
    total_seen: u32,
    /// Frames admitted to the reservoir, incremented on BOTH the admit and the
    /// evict path in [`Self::offer`]. Monotonic: unlike `reservoir.len()` it
    /// does not freeze when the reservoir reaches `max_reservoir`.
    accepted: u32,
    /// Frames declined because [`EmbedSource::embed`] returned `Ok(None)`,
    /// i.e. no face was detected. A real, user-actionable reason — this used
    /// to be a silent drop.
    rejected_no_face: u32,
    /// Frames declined because the reservoir was full and the candidate did
    /// not beat the worst retained candidate.
    rejected_below_floor: u32,
    /// Frames declined because the frame failed structural validation.
    rejected_torn: u32,
    /// Frames declined because the embedder errored on the frame.
    rejected_embed_error: u32,
    /// Measurements of the most recently judged frame. `None` before the
    /// first frame, and cleared again whenever a frame yields no detection.
    last_metrics: Option<FrameMetrics>,
    /// Tells the lit half of the emitter strobe from the unlit half.
    strobe: StrobeGate,
    /// The frame being measured, small, for the person enrolling to see.
    preview: PreviewSlot,
    phase: CapturePhase,
}

/// How many unlit strobe frames one [`EnrollmentCapture::pump`] passes over
/// before it measures whatever comes next. A strobe alternates, so one is the
/// normal case; the bound is what keeps a scene that has gone dark for real
/// from being passed over for ever, and reaching it is what tells the gate
/// that its idea of "lit" is out of date ([`StrobeGate::relearn_from`]).
const MAX_UNLIT_SKIPS: usize = 3;

/// Tells the lit half of an emitter strobe from the unlit half, by
/// brightness.
///
/// The reference camera's firmware lights the emitter on every other frame.
/// The unlit frames exist for the liveness differential at verification;
/// enrollment has no use for them, and measuring them reported "no face"
/// for half of all frames (issue #44). Which half is which cannot be had from
/// frame parity — a dropped frame or a flushed ring shifts it — so the gate
/// looks at the picture: a frame is unlit when it is much darker than the lit
/// frames seen lately.
#[derive(Debug, Clone, Copy, Default)]
struct StrobeGate {
    /// Brightness of recent lit frames (mean of 0–255 samples).
    lit_level: f32,
}

impl StrobeGate {
    /// A frame less than this fraction as bright as the recent lit ones is
    /// unlit. On the reference camera the two halves differ by orders of
    /// magnitude; where ambient infrared makes them alike, both pass.
    const UNLIT_RATIO: f32 = 0.5;
    /// Per-frame decay of the reference, so that it follows auto-exposure
    /// and a changing scene downwards.
    const DECAY: f32 = 0.95;

    fn is_lit(&mut self, mean_luma: f32) -> bool {
        self.lit_level = (self.lit_level * Self::DECAY).max(mean_luma);
        mean_luma >= self.lit_level * Self::UNLIT_RATIO
    }

    /// Start over from a frame that is measured whatever it shows, because
    /// too many before it were passed over ([`MAX_UNLIT_SKIPS`]).
    ///
    /// That many in a row means the level is wrong: the picture has become
    /// darker than the gate remembers, and it is taking lit frames for unlit
    /// ones. Waiting for the level to decay does not get out of that. An odd
    /// number of frames is passed over and the next one measured, so on a
    /// strobe of two the measured frame is the same half every time, the
    /// unlit one, for as long as the decay takes (well over a second after a
    /// tenfold drop). Taking this frame as the level does: if it is the
    /// unlit half, the lit frame after it is far brighter and becomes the
    /// level in its turn.
    fn relearn_from(&mut self, mean_luma: f32) {
        self.lit_level = mean_luma;
    }
}

/// Mean of a sample of the frame's bytes: its brightness on a 0–255 scale,
/// closely enough to tell a lit frame from an unlit one.
fn mean_luma(frame: &Frame) -> f32 {
    let (sum, n) = frame
        .data
        .iter()
        .step_by(7)
        .fold((0u64, 0u64), |(sum, n), b| (sum + u64::from(*b), n + 1));
    if n == 0 {
        0.0
    } else {
        sum as f32 / n as f32
    }
}

/// Longest side of a [`PreviewFrame`], in pixels.
pub const PREVIEW_MAX_SIDE: u32 = 320;

/// What the person enrolling is shown so that they can put their face in the
/// middle of the picture (issue #47): the frame the session is measuring, as
/// 8-bit grey, shrunk until neither side is longer than [`PREVIEW_MAX_SIDE`].
///
/// It is the one piece of image data that leaves the daemon, and it does so
/// on these terms only:
///
/// - it goes to the bus connection that started the session and to nobody
///   else, root on another connection included (see
///   [`Manager3Service::preview_frame`](crate::manager::dbus::Manager3Service::preview_frame));
/// - that connection fetches it; it is never sent, because a signal on the
///   system bus is there for anybody to hear;
/// - a session holds one, in memory, overwritten by the next and gone when
///   capturing stops. It is not written to disk and not logged: `Debug`
///   prints its size and nothing of the picture;
/// - it is zeroized when dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height` samples, row by row from the top left.
    pub pixels: Vec<u8>,
}

impl PreviewFrame {
    /// Shrink `frame` by the smallest whole factor that brings both sides
    /// within [`PREVIEW_MAX_SIDE`], averaging each square of that many pixels
    /// into one. `None` for anything but 8-bit grey of the size it declares:
    /// enrollment measures nothing else either.
    fn from_frame(frame: &Frame) -> Option<Self> {
        if frame.format != PixFmt::Grey8 {
            return None;
        }
        let (width, height) = (frame.width as usize, frame.height as usize);
        if width == 0 || height == 0 || frame.data.len() != width.checked_mul(height)? {
            return None;
        }
        let factor = width.max(height).div_ceil(PREVIEW_MAX_SIDE as usize);
        // Columns and rows that do not fill a whole square are left off.
        let (out_width, out_height) = (width / factor, height / factor);
        if out_width == 0 || out_height == 0 {
            return None;
        }
        let area = (factor * factor) as u64;
        let mut pixels = Vec::with_capacity(out_width * out_height);
        for out_y in 0..out_height {
            for out_x in 0..out_width {
                let mut sum = 0u64;
                for row in 0..factor {
                    let start = (out_y * factor + row) * width + out_x * factor;
                    sum += frame.data[start..start + factor]
                        .iter()
                        .map(|&sample| u64::from(sample))
                        .sum::<u64>();
                }
                pixels.push(((sum + area / 2) / area) as u8);
            }
        }
        Some(Self {
            width: out_width as u32,
            height: out_height as u32,
            pixels,
        })
    }
}

impl std::fmt::Debug for PreviewFrame {
    /// The size only. A derived `Debug` would put the picture into whatever
    /// log line the value ended up in.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl Drop for PreviewFrame {
    fn drop(&mut self) {
        self.pixels.zeroize();
    }
}

/// The one [`PreviewFrame`] a session holds. The capture writes it; whoever
/// answers the session's owner reads it through a second handle on the same
/// slot, and so never has to reach into the worker thread that owns the
/// capture.
#[derive(Clone, Default)]
pub struct PreviewSlot(Arc<Mutex<Option<PreviewFrame>>>);

impl PreviewSlot {
    /// A copy of the frame, if there is one.
    pub fn get(&self) -> Option<PreviewFrame> {
        self.lock().clone()
    }

    /// Put `frame` in place of the one held, which is zeroized as it goes.
    fn set(&self, frame: Option<PreviewFrame>) {
        *self.lock() = frame;
    }

    fn lock(&self) -> MutexGuard<'_, Option<PreviewFrame>> {
        // A poisoned lock means a panic while a frame was being swapped in;
        // the slot holds a whole frame or none either way.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl EnrollmentCapture {
    /// Build a new capturing session. `capture`/`embed` are `None` when the
    /// manager has no capture factory configured (the session can still be
    /// created for authorization/bus tests but produces no templates).
    /// `peer_bus_name` is the D-Bus unique connection name (empty for the PAM
    /// socket path) used by [`ManagerService::handle_disconnect_by_bus_name`]
    /// to cancel sessions when the caller vanishes from the bus.
    pub fn new(
        target_uid: u32,
        peer_uid: u32,
        peer_bus_name: String,
        name: String,
        capture: Option<Box<dyn CaptureSource>>,
        embed: Option<Box<dyn EmbedSource>>,
        max_reservoir: usize,
    ) -> Self {
        let max_reservoir = max_reservoir.max(1);
        Self {
            target_uid,
            peer_uid,
            peer_bus_name,
            name,
            capture,
            embed,
            reservoir: Vec::with_capacity(max_reservoir),
            max_reservoir,
            total_seen: 0,
            accepted: 0,
            rejected_no_face: 0,
            rejected_below_floor: 0,
            rejected_torn: 0,
            rejected_embed_error: 0,
            last_metrics: None,
            strobe: StrobeGate::default(),
            preview: PreviewSlot::default(),
            phase: CapturePhase::Capturing,
        }
    }

    pub fn target_uid(&self) -> u32 {
        self.target_uid
    }

    pub fn peer_uid(&self) -> u32 {
        self.peer_uid
    }

    pub fn peer_bus_name(&self) -> &str {
        &self.peer_bus_name
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn phase(&self) -> CapturePhase {
        self.phase
    }

    pub fn reservoir_len(&self) -> usize {
        self.reservoir.len()
    }

    pub fn total_seen(&self) -> u32 {
        self.total_seen
    }

    /// The picture the person enrolling may be shown: the frame measured
    /// last, while the session is capturing. See [`PreviewFrame`].
    pub fn preview(&self) -> Option<PreviewFrame> {
        self.preview.get()
    }

    /// A second handle on the session's preview, for answering the session's
    /// owner while a worker thread owns the capture.
    pub fn preview_slot(&self) -> PreviewSlot {
        self.preview.clone()
    }

    /// Frames admitted to the reservoir over the session, including those that
    /// evicted a worse candidate. Monotonic; see [`Self::reservoir_len`] for
    /// the capped count of candidates currently held.
    pub fn frames_accepted(&self) -> u32 {
        self.accepted
    }

    /// Frames declined, summed across every stated reason. Together with
    /// [`Self::frames_accepted`] this always equals [`Self::total_seen`].
    pub fn frames_rejected(&self) -> u32 {
        self.rejected_no_face
            .saturating_add(self.rejected_below_floor)
            .saturating_add(self.rejected_torn)
            .saturating_add(self.rejected_embed_error)
    }

    /// Pull one frame from the capture source, embed it, offer it to the
    /// reservoir, and return the coarse progress snapshot. Unlit frames of an
    /// emitter strobe are passed over first (see [`StrobeGate`]); they are
    /// neither counted nor reported, nor shown: the frame that is measured is
    /// the one that becomes the [`preview`](Self::preview). Returns `Ok(None)`
    /// when the capture source is exhausted (`Ok(None)` from
    /// [`CaptureSource::next_frame`]).
    pub fn pump(&mut self) -> Result<Option<ProgressSnapshot>, ApiError> {
        if self.phase != CapturePhase::Capturing {
            return Err(ApiError::State("session not in capturing phase".into()));
        }
        let capture = self
            .capture
            .as_mut()
            .ok_or_else(|| ApiError::State("no capture source for session".into()))?;
        let embed = self
            .embed
            .as_mut()
            .ok_or_else(|| ApiError::State("no embed source for session".into()))?;
        let mut passed_over = 0;
        let mut restarted = false;
        let frame = loop {
            let frame = match capture.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => {
                    // The last frame of a source that has run out is not a
                    // picture of now.
                    self.preview.set(None);
                    return Ok(None);
                }
                Err(CaptureError::NotStarted) if !restarted => {
                    capture
                        .start()
                        .map_err(|e| ApiError::State(format!("capture start: {e}")))?;
                    restarted = true;
                    continue;
                }
                Err(e) => return Err(ApiError::State(format!("capture: {e}"))),
            };
            let luma = mean_luma(&frame);
            if passed_over == MAX_UNLIT_SKIPS {
                self.strobe.relearn_from(luma);
            } else if !self.strobe.is_lit(luma) {
                passed_over += 1;
                continue;
            }
            break frame;
        };
        if let Err(e) = frame.validate() {
            // A torn/malformed frame was still pulled off the device: count it
            // as seen AND rejected so `seen == accepted + rejected` holds.
            self.total_seen += 1;
            self.rejected_torn += 1;
            return Err(ApiError::State(format!("frame validate: {e}")));
        }
        self.total_seen += 1;
        // Shown whether or not a face is found in it: an empty picture is how
        // the person enrolling sees that they are out of view.
        self.preview.set(PreviewFrame::from_frame(&frame));
        let embedded = match embed.embed(&frame) {
            Ok(v) => v,
            Err(e) => {
                self.rejected_embed_error += 1;
                return Err(e);
            }
        };
        let (embedding, metrics) = match embedded {
            Some(v) => v,
            None => {
                // `Ok(None)` means "no face detected" (see `EmbedSource`), a
                // real user-actionable rejection, not a frame to drop silently.
                // There are no measurements to guide with, so the last ones
                // are cleared rather than left to go stale.
                self.rejected_no_face += 1;
                self.last_metrics = None;
                return Ok(Some(self.snapshot()));
            }
        };
        self.last_metrics = Some(metrics);
        // What the guidance is computed from, for reading a live scan back
        // out of the journal (`RUST_LOG=…session=debug`). Geometry and
        // exposure of the frame only; nothing of the face itself.
        tracing::debug!(
            seen = self.total_seen,
            face_fraction = metrics.face_fraction,
            detection = metrics.detection_confidence,
            yaw_deg = metrics.yaw_deg,
            roll_deg = metrics.roll_deg,
            illumination = metrics.illumination,
            saturated = metrics.saturated_fraction,
            blur = metrics.blur,
            "enrollment frame measured"
        );
        self.offer(Candidate::new(embedding, metrics, frame.data));
        Ok(Some(self.snapshot()))
    }

    /// Drain the capture source until exhaustion or the pump budget, then
    /// finish. A no-op when no capture source is configured (the session
    /// produces an empty template set on the subsequent [`Self::finish`]).
    pub fn pump_until_exhausted(&mut self) -> Result<(), ApiError> {
        if self.capture.is_none() || self.embed.is_none() {
            return Ok(());
        }
        for _ in 0..PUMP_BUDGET {
            match self.pump()? {
                Some(_) => continue,
                None => break,
            }
        }
        Ok(())
    }

    /// Stop capturing, select the template set to store, zeroize the
    /// reservoir, and transition to `Finished`. Only callable from the
    /// [`Stopped`](CapturePhase::Stopped) phase — a Capturing session must
    /// [`stop`](Self::stop) first. This enforces the Stop→Commit flow so the
    /// caller always has a review checkpoint before persistence.
    pub fn finish(&mut self) -> Result<FinishedCapture, ApiError> {
        let finished = self.templates_for_commit()?;
        self.preview.set(None);
        self.zeroize_reservoir();
        self.phase = CapturePhase::Finished;
        Ok(finished)
    }

    /// What [`finish`](Self::finish) would hand over, with the session left
    /// as it is: stopped, its reservoir intact. For a save that can still
    /// fail after the templates were chosen (issue #53): the scan stays
    /// reviewable until the store has taken it, and is ended with
    /// [`cancel`](Self::cancel) once it has. Only callable from the
    /// [`Stopped`](CapturePhase::Stopped) phase.
    pub fn templates_for_commit(&self) -> Result<FinishedCapture, ApiError> {
        if self.phase != CapturePhase::Stopped {
            return Err(ApiError::State("session not in stopped phase".into()));
        }
        if self.reservoir.len() < MIN_CANDIDATES {
            return Ok(FinishedCapture {
                templates: Vec::new(),
                quality_scalar: 0.0,
            });
        }
        let selected_idx = select_gallery(&self.reservoir);
        let mut templates = Vec::with_capacity(selected_idx.len());
        let mut quality_sum: f32 = 0.0;
        for (rank, &i) in selected_idx.iter().enumerate() {
            let c = &self.reservoir[i];
            templates.push(Template {
                vector: c.embedding.clone(),
                quality: c.quality as f32 / 100.0,
                is_anchor: rank == 0,
            });
            quality_sum += c.quality as f32;
        }
        let quality_scalar = quality_sum / selected_idx.len() as f32 / 100.0;
        Ok(FinishedCapture {
            templates,
            quality_scalar,
        })
    }

    /// Discard everything and zeroize held buffers, the preview included.
    /// Idempotent.
    pub fn cancel(&mut self) {
        self.zeroize_reservoir();
        self.preview.set(None);
        if let Some(mut c) = self.capture.take() {
            c.stop();
        }
        self.embed = None;
        self.phase = CapturePhase::Cancelled;
    }

    /// Coarse progress snapshot for the `EnrollmentProgress` signal.
    pub fn snapshot(&self) -> ProgressSnapshot {
        let avg_quality = if self.reservoir.is_empty() {
            0.0
        } else {
            self.reservoir.iter().map(|c| c.score() as f32).sum::<f32>()
                / self.reservoir.len() as f32
                / 100.0
        };
        let coverage = if self.max_reservoir == 0 {
            0
        } else {
            ((self.reservoir.len() as u32 * 100) / self.max_reservoir as u32).min(100)
        };
        let frames_rejected = self.frames_rejected();
        debug_assert_eq!(
            self.total_seen,
            self.accepted + frames_rejected,
            "every seen frame must be accepted or rejected for a stated reason"
        );
        ProgressSnapshot {
            frames_captured: self.total_seen,
            quality: QualityLabel::from_scalar(avg_quality),
            coverage_percent: coverage,
            frames_accepted: self.accepted,
            frames_rejected,
            rejected_no_face: self.rejected_no_face,
            rejected_below_floor: self.rejected_below_floor,
            rejected_torn: self.rejected_torn,
            rejected_embed_error: self.rejected_embed_error,
            metrics: self.last_metrics,
        }
    }

    /// Measurements of the most recently judged frame, if any.
    pub fn last_metrics(&self) -> Option<FrameMetrics> {
        self.last_metrics
    }

    /// Transition Capturing→Stopped. Retains the bounded reservoir (does NOT
    /// zeroize it) and drops the preview. Stops the capture source (emitter
    /// off) but keeps the embed source for a subsequent
    /// [`resume`](Self::resume). Idempotent: calling `stop()` when already
    /// [`Stopped`](CapturePhase::Stopped) is a no-op.
    pub fn stop(&mut self) -> Result<(), ApiError> {
        if self.phase == CapturePhase::Stopped {
            return Ok(());
        }
        if self.phase != CapturePhase::Capturing {
            return Err(ApiError::State("stop requires capturing phase".into()));
        }
        if let Some(c) = self.capture.as_mut() {
            // A consumer slower than the sensor is the difference between a
            // session that enrols and one that quietly produces nothing, and
            // it leaves no other trace. Say so once, at stop, rather than
            // letting the operator infer it from an empty template set.
            let dropped = c.dropped_frames();
            if dropped > 0 {
                tracing::warn!(
                    dropped,
                    seen = self.total_seen,
                    accepted = self.accepted,
                    "capture could not keep up: frames were produced and lost"
                );
            }
            c.stop();
        }
        // Nothing is being captured, so there is nothing to show; the
        // reservoir stays for the review, the picture does not.
        self.preview.set(None);
        self.phase = CapturePhase::Stopped;
        Ok(())
    }

    /// Transition Stopped→Capturing. Restarts the capture source. The
    /// reservoir is preserved across the Stop→Resume cycle.
    ///
    /// A stopped session does not hold the camera, so the restart can find
    /// it taken. That comes back as [`ResumeError::CameraBusy`] with the
    /// session still stopped, to be resumed again later.
    pub fn resume(&mut self) -> Result<(), ResumeError> {
        if self.phase != CapturePhase::Stopped {
            return Err(ApiError::State("resume requires stopped phase".into()).into());
        }
        if let Some(c) = self.capture.as_mut() {
            c.start().map_err(|e| match e {
                CaptureError::Busy(detail) => ResumeError::CameraBusy(detail),
                other => ApiError::State(format!("capture restart: {other}")).into(),
            })?;
        }
        self.phase = CapturePhase::Capturing;
        Ok(())
    }

    /// Return a frozen privacy-safe summary of the stopped session. Only
    /// callable in the [`Stopped`](CapturePhase::Stopped) phase.
    pub fn review_snapshot(&self) -> Result<ReviewSnapshot, ApiError> {
        if self.phase != CapturePhase::Stopped {
            return Err(ApiError::State("review requires stopped phase".into()));
        }
        // Same quantity the capture screen reports under the same label.
        let frames_accepted = self.accepted;
        let ready_to_save = self.reservoir.len() >= MIN_CANDIDATES;
        let quality_percent = self.avg_quality_percent();
        let diversity_percent = self.diversity_percent();
        let guidance = self.review_guidance(diversity_percent);
        Ok(ReviewSnapshot {
            ready_to_save,
            quality_percent,
            diversity_percent,
            frames_accepted,
            guidance,
        })
    }

    fn avg_quality_percent(&self) -> u32 {
        if self.reservoir.is_empty() {
            return 0;
        }
        let avg = self.reservoir.iter().map(|c| c.quality as f32).sum::<f32>()
            / self.reservoir.len() as f32;
        observation::clamp_percent(avg)
    }

    /// What the capture screen was shown for each kept frame, averaged: the
    /// review screen's input, the aggregate counterpart of
    /// [`Self::last_metrics`]. `None` when nothing is kept.
    ///
    /// Each frame is turned into an observation by
    /// [`observation::observation_from`], as it was when it was captured,
    /// and the observations are averaged. Averaging the measurements first
    /// and judging the mean applied the rules to a frame that never existed:
    /// the mean yaw of a frontal frame and one turned past the limit lies
    /// inside the wanted range, and read as a faultless pose (issue #61).
    fn mean_observation(&self, diversity_percent: u32) -> Option<CaptureObservation> {
        let n = self.reservoir.len();
        if n == 0 {
            return None;
        }
        let mut sums = [0u32; 6];
        for c in &self.reservoir {
            let o = observation::observation_from(&c.metrics, 0);
            let fields = [
                o.detection_suitability,
                o.landmark_stability,
                o.blur_estimate,
                o.pose_frontality,
                o.illumination,
                o.face_extent,
            ];
            for (sum, field) in sums.iter_mut().zip(fields) {
                *sum += u32::from(field);
            }
        }
        let mean = |sum: u32| observation::clamp_percent(sum as f32 / n as f32).min(100) as u8;
        Some(CaptureObservation {
            detection_suitability: mean(sums[0]),
            landmark_stability: mean(sums[1]),
            blur_estimate: mean(sums[2]),
            pose_frontality: mean(sums[3]),
            illumination: mean(sums[4]),
            face_extent: mean(sums[5]),
            embedding_spread: diversity_percent.min(100) as u8,
        })
    }

    /// How many of the kept frames show each head turn.
    fn pose_counts(&self) -> [usize; POSE_BINS] {
        let mut counts = [0; POSE_BINS];
        for c in &self.reservoir {
            counts[c.pose_bin()] += 1;
        }
        counts
    }

    /// Kept frames at which one head turn counts in full.
    fn pose_target(&self) -> usize {
        (self.max_reservoir / POSE_BINS).clamp(1, POSE_BIN_TARGET)
    }

    /// "Angle variety": how much of the range of head turns the kept frames
    /// cover, as a 0-100 percentage. Each of the [`POSE_BINS`] turns
    /// contributes a fifth once [`Self::pose_target`] frames of it are kept,
    /// and proportionally less before. Looking straight ahead is one of the
    /// five, so a scan with the head held still ends at 20.
    ///
    /// A reservoir smaller than the number of turns cannot hold a frame of
    /// each, and measured in fifths it could never be full. It is measured
    /// against what it can hold instead: full when every frame in it shows
    /// another turn. (Production's reservoir holds a hundred; this is for
    /// the small ones tests and tools use.)
    ///
    /// This MUST be the only quantity reported as "diversity" on either the
    /// capture screen or the review screen. Reservoir *fill*
    /// ([`ProgressSnapshot::coverage_percent`]) is a different quantity: it
    /// reaches 100% once the bounded reservoir is full, however alike the
    /// retained candidates are (USA-0b).
    ///
    /// It used to be the mean pairwise distance between the kept embeddings.
    /// Embeddings are built to be the same for one person from any angle, so
    /// that number stayed at a few percent whatever the person did (measured
    /// on the reference host: never above 5), and nothing that waited for it
    /// to fill ever happened (issue #44).
    pub fn diversity_percent(&self) -> u32 {
        let target = self.pose_target();
        let covered: usize = self.pose_counts().iter().map(|n| (*n).min(target)).sum();
        let reachable = (target * POSE_BINS).min(self.max_reservoir);
        observation::clamp_percent(covered as f32 * 100.0 / reachable as f32)
    }

    /// Derive the review-screen guidance from the same
    /// [`CaptureObservation`] shape the capture screen uses, built from the
    /// same measurements by the same rules: the capture screen from the
    /// latest frame, the review screen from the mean of what every kept
    /// frame was judged to be ([`Self::mean_observation`]). Neither screen
    /// fabricates an input, so their guidance can differ only where the
    /// underlying frames differ.
    ///
    /// The observation's variety field (`embedding_spread`) carries the
    /// measured [`Self::diversity_percent`]. [`observation::derive_guidance`]
    /// does not read it today; feeding it the real value means the ladder
    /// can start reading it without silently diverging the two screens.
    fn review_guidance(&self, diversity_percent: u32) -> String {
        // Nothing was retained, so there is nothing to have an opinion
        // about: the default observation reports Centering, which is what an
        // empty session should say.
        let obs = self.mean_observation(diversity_percent).unwrap_or_default();
        guidance_to_snake_case(observation::derive_guidance(&obs))
    }

    /// Offer a measured frame to the reservoir.
    ///
    /// While there is room every frame is kept. Once it is full a frame has
    /// to take another's place, and whose depends on the head turn it shows:
    ///
    /// - A turn the reservoir holds clearly less of than of its most
    ///   frequent one takes the worst frame of that most frequent turn —
    ///   provided the newcomer is itself worth keeping. Quality favours
    ///   frontal frames, so without this a person who starts by looking at
    ///   the camera fills the reservoir with frontal frames that no turned
    ///   frame can beat afterwards.
    /// - Otherwise it competes within its own turn, and is kept only if it
    ///   is better than the worst frame there.
    fn offer(&mut self, candidate: Candidate) {
        if self.reservoir.len() < self.max_reservoir {
            self.accepted += 1;
            self.reservoir.push(candidate);
            return;
        }
        let counts = self.pose_counts();
        let turn = candidate.pose_bin();
        let (crowded, most) = counts
            .iter()
            .copied()
            .enumerate()
            .max_by_key(|&(_, n)| n)
            .unwrap_or((turn, 0));
        // "Clearly less": a difference of one would only swap which turn is
        // the larger, and the next frame would swap it back.
        let makes_room =
            counts[turn] + 1 < most && u32::from(candidate.score()) > observation::QUALITY_LOW_MAX;
        // An empty turn has nobody to compete with; such a frame is held to
        // the whole reservoir's floor instead.
        let rivals = if makes_room {
            Some(crowded)
        } else if counts[turn] > 0 {
            Some(turn)
        } else {
            None
        };
        let worst = self
            .reservoir
            .iter()
            .enumerate()
            .filter(|(_, c)| rivals.is_none_or(|bin| c.pose_bin() == bin))
            .map(|(i, c)| (i, c.score()))
            .min_by_key(|&(_, score)| score);
        match worst {
            Some((idx, floor)) if makes_room || candidate.score() > floor => {
                // Taking a kept frame's place IS an acceptance: the frame
                // made it into the retained set. Counting it as a rejection
                // is what made a 2000-frame session claim 1900 rejected.
                self.accepted += 1;
                let mut dropped = std::mem::replace(&mut self.reservoir[idx], candidate);
                dropped.raw_frame.zeroize();
                dropped.embedding.zeroize();
            }
            _ => {
                self.rejected_below_floor += 1;
                let mut dropped = candidate;
                dropped.raw_frame.zeroize();
                dropped.embedding.zeroize();
            }
        }
    }

    /// Pump until the source runs out, without finishing the session.
    #[cfg(test)]
    fn pump_until_exhausted_for_test(&mut self) {
        while matches!(self.pump(), Ok(Some(_))) {}
    }

    /// Offer one measured frame to the reservoir directly.
    #[cfg(test)]
    fn offer_for_test(&mut self, embedding: Vec<f32>, metrics: FrameMetrics) {
        self.total_seen += 1;
        self.offer(Candidate::new(embedding, metrics, Vec::new()));
    }

    fn zeroize_reservoir(&mut self) {
        for c in self.reservoir.drain(..) {
            let mut dropped = c;
            dropped.raw_frame.zeroize();
            dropped.embedding.zeroize();
        }
    }
}

impl Drop for EnrollmentCapture {
    fn drop(&mut self) {
        self.zeroize_reservoir();
        // The service holds another handle on the slot, so the frame would
        // outlive the session if it were only left to be dropped with it.
        self.preview.set(None);
        if let Some(mut c) = self.capture.take() {
            c.stop();
        }
    }
}

/// Places in the stored gallery a head turn is entitled to.
fn gallery_quota(turn: usize) -> usize {
    if turn == POSE_FRONT_BIN {
        SELECT_N.saturating_sub((POSE_BINS - 1) * GALLERY_PER_SIDE_TURN)
    } else {
        GALLERY_PER_SIDE_TURN
    }
}

/// The head turns other than the front, the ones nearest it first.
fn side_turns() -> impl Iterator<Item = usize> {
    (1..=POSE_FRONT_BIN).flat_map(|away| [POSE_FRONT_BIN - away, POSE_FRONT_BIN + away])
}

/// Which frames of the reservoir, [`SELECT_N`] at most, are stored as
/// templates (issue #61).
///
/// The gallery follows the head turns the reservoir is balanced over: four
/// places for the front and one for each other turn ([`gallery_quota`]). A
/// turn with nothing to offer gives its place to the front, and places the
/// front cannot fill go round the other turns that still have frames, the
/// ones nearest the front first. Within a turn the best-rated frames are
/// taken; among frames rated alike, the one least like what is already
/// chosen.
///
/// No frame rated low ([`observation::QUALITY_LOW_MAX`]) is chosen while a
/// better one is left anywhere: the better frames are shared out first, by
/// the rule above, and the poor ones only fill what is then still empty.
///
/// It used to be the best frame and then, seven times, whichever frame was
/// least like those chosen. In a reservoir that is balanced over the head
/// turns on purpose those are the frames turned furthest, so the gallery was
/// drawn to the edges and nothing kept a poor frame out of it.
///
/// The first index returned is the best frame of the front, or of the turn
/// nearest it that has one: the anchor.
fn select_gallery(reservoir: &[Candidate]) -> Vec<usize> {
    let mut selected: Vec<usize> = Vec::with_capacity(SELECT_N.min(reservoir.len()));
    let mut taken = [0usize; POSE_BINS];
    let is_low = |i: &usize| u32::from(reservoir[*i].score()) <= observation::QUALITY_LOW_MAX;
    let (low, better): (Vec<usize>, Vec<usize>) = (0..reservoir.len()).partition(is_low);
    for pool in [better, low] {
        let places = SELECT_N.saturating_sub(selected.len());
        let mut by_turn: [Vec<usize>; POSE_BINS] = std::array::from_fn(|_| Vec::new());
        for i in pool {
            by_turn[reservoir[i].pose_bin()].push(i);
        }
        let shares = gallery_shares(&by_turn.each_ref().map(Vec::len), &taken, places);
        for turn in std::iter::once(POSE_FRONT_BIN).chain(side_turns()) {
            take_best(reservoir, &mut by_turn[turn], shares[turn], &mut selected);
            taken[turn] += shares[turn];
        }
    }
    selected
}

/// How many of `places` each head turn gets, given how many frames each has
/// on `offer` and how many places each has `taken` already.
fn gallery_shares(
    offer: &[usize; POSE_BINS],
    taken: &[usize; POSE_BINS],
    places: usize,
) -> [usize; POSE_BINS] {
    let mut shares = [0usize; POSE_BINS];
    let mut left = places;
    // What each turn is entitled to, the front first.
    for turn in std::iter::once(POSE_FRONT_BIN).chain(side_turns()) {
        let owed = gallery_quota(turn).saturating_sub(taken[turn]);
        shares[turn] = owed.min(offer[turn]).min(left);
        left -= shares[turn];
    }
    // Places nobody claimed: to the front, as far as it has frames.
    let more = left.min(offer[POSE_FRONT_BIN] - shares[POSE_FRONT_BIN]);
    shares[POSE_FRONT_BIN] += more;
    left -= more;
    // And what the front cannot use, one at a time round the other turns.
    while left > 0 {
        let before = left;
        for turn in side_turns() {
            if left > 0 && shares[turn] < offer[turn] {
                shares[turn] += 1;
                left -= 1;
            }
        }
        if left == before {
            break;
        }
    }
    shares
}

/// Move `count` frames from `pool` to `selected`: the best rated, and among
/// those rated alike the one least like the frames selected so far (the sum
/// of its cosine similarities to them; the first such frame when nothing
/// tells them apart).
fn take_best(
    reservoir: &[Candidate],
    pool: &mut Vec<usize>,
    count: usize,
    selected: &mut Vec<usize>,
) {
    for _ in 0..count {
        let Some(best) = pool.iter().map(|&i| reservoir[i].score()).max() else {
            return;
        };
        let mut pick: Option<(usize, f32)> = None;
        for (pos, &i) in pool.iter().enumerate() {
            if reservoir[i].score() != best {
                continue;
            }
            let likeness: f32 = selected
                .iter()
                .map(|&s| cosine_similarity(&reservoir[i].embedding, &reservoir[s].embedding))
                .sum();
            if pick.is_none_or(|(_, least)| likeness < least) {
                pick = Some((pos, likeness));
            }
        }
        if let Some((pos, _)) = pick {
            selected.push(pool.remove(pos));
        }
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na > 1e-10 && nb > 1e-10 {
        dot / (na * nb)
    } else {
        0.0
    }
}

/// Canonical snake_case wire form of a [`Guidance`] variant. This is the ONLY
/// serialization permitted on the D-Bus surface: it must stay in lockstep with
/// `namtor_client::types::Guidance::from_wire`. Never use `format!("{:?}")` —
/// `Debug` prints `MoveCloser`, which lowercases to the unparseable
/// `movecloser` and leaves the UI displaying a raw token.
pub(crate) fn guidance_to_snake_case(g: Guidance) -> String {
    use Guidance::*;
    match g {
        Centering => "centering",
        MoveCloser => "move_closer",
        MoveBack => "move_back",
        BetterLighting => "better_lighting",
        HoldStill => "hold_still",
        FaceFront => "face_front",
        LookingGood => "looking_good",
        Capturing => "capturing",
        InsufficientPose => "insufficient_pose",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_capture::frame::{EmitterState, PixFmt};
    use namtor_capture::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};
    use std::time::Duration;

    /// Replay capture source: serves a pre-loaded vector of frames, then
    /// returns `Ok(None)`.
    struct ReplaySource {
        caps: SourceCaps,
        frames: Vec<Frame>,
        idx: usize,
        started: bool,
    }

    impl ReplaySource {
        fn new(frames: Vec<Frame>) -> Self {
            Self {
                caps: SourceCaps {
                    spectrum: Spectrum::Ir,
                    format: PixFmt::Grey8,
                    width: 8,
                    height: 8,
                    fps: 30,
                    has_metadata: false,
                },
                frames,
                idx: 0,
                started: false,
            }
        }
    }

    impl CaptureSource for ReplaySource {
        fn caps(&self) -> SourceCaps {
            self.caps
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            self.started = true;
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            if !self.started {
                return Err(CaptureError::NotStarted);
            }
            if self.idx >= self.frames.len() {
                return Ok(None);
            }
            let f = self.frames[self.idx].clone();
            self.idx += 1;
            Ok(Some(f))
        }
        fn stop(&mut self) {
            self.started = false;
        }
    }

    fn grey_frame(byte: u8, w: u32, h: u32) -> Frame {
        Frame {
            data: vec![byte; (w * h) as usize],
            format: PixFmt::Grey8,
            width: w,
            height: h,
            ts_mono: Duration::from_millis(0),
            sof: None,
            emitter: EmitterState::On,
            quality: None,
        }
    }

    #[test]
    fn pump_pulls_frames_and_populates_reservoir() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(100 + i, 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        for _ in 0..5 {
            assert!(s.pump().unwrap().is_some());
        }
        assert!(s.pump().unwrap().is_none(), "source exhausted");
        assert_eq!(s.total_seen(), 5);
        assert_eq!(s.reservoir_len(), 5);
        assert_eq!(s.phase(), CapturePhase::Capturing);
    }

    #[test]
    fn finish_selects_diverse_templates_and_zeroizes() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i, 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        s.pump_until_exhausted().unwrap();
        s.stop().unwrap();
        let finished = s.finish().unwrap();
        assert!(finished.templates.len() <= 8);
        assert!(!finished.templates.is_empty());
        assert!(finished.templates[0].is_anchor);
        assert_eq!(s.phase(), CapturePhase::Finished);
        assert_eq!(s.reservoir_len(), 0, "reservoir zeroized after finish");
    }

    #[test]
    fn finish_with_too_few_candidates_yields_empty_templates() {
        let frames = vec![grey_frame(100, 8, 8)];
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        s.pump().unwrap();
        s.stop().unwrap();
        let finished = s.finish().unwrap();
        assert!(finished.templates.is_empty());
    }

    #[test]
    fn cancel_zeroizes_and_stops_capture() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(100 + i, 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        assert_eq!(s.reservoir_len(), 0);
    }

    #[test]
    fn cancel_is_idempotent() {
        let frames: Vec<Frame> = (0..3).map(|i| grey_frame(100 + i, 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        for _ in 0..2 {
            s.pump().unwrap();
        }
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        assert_eq!(s.reservoir_len(), 0);
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        assert_eq!(s.reservoir_len(), 0, "second cancel is a no-op");
    }

    #[test]
    fn peer_bus_name_stored_and_accessible() {
        let s = EnrollmentCapture::new(1000, 1000, ":1.99".into(), "alice".into(), None, None, 10);
        assert_eq!(s.peer_bus_name(), ":1.99");
    }

    #[test]
    fn pump_after_cancel_errors() {
        let frames = vec![grey_frame(100, 8, 8)];
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            100,
        );
        s.cancel();
        assert!(s.pump().is_err());
    }

    #[test]
    fn reservoir_evicts_lowest_quality_when_full() {
        let mut s = EnrollmentCapture::new(1000, 1000, ":1.42".into(), "a".into(), None, None, 3);
        // Manually offer candidates via the internal path through pump would
        // need a capture source; instead exercise offer through a tiny source.
        let frames = vec![
            grey_frame(50, 8, 8),
            grey_frame(60, 8, 8),
            grey_frame(70, 8, 8),
            grey_frame(80, 8, 8),
        ];
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        s.capture = Some(capture);
        s.embed = Some(embed);
        for _ in 0..4 {
            s.pump().unwrap();
        }
        assert_eq!(s.reservoir_len(), 3, "reservoir stays bounded");
    }

    #[test]
    fn snapshot_reports_coarse_progress_without_biometrics() {
        let frames: Vec<Frame> = (0..10).map(|_| grey_frame(130, 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            10,
        );
        for _ in 0..5 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        assert_eq!(snap.frames_captured, 5);
        assert!(snap.coverage_percent <= 100);
        // Quality label is a coarse enum, not a score.
        assert!(matches!(
            snap.quality,
            QualityLabel::Low | QualityLabel::Medium | QualityLabel::High
        ));
    }

    /// Embedder that reports "no face detected" (`Ok(None)`) for every second
    /// frame. Exercises the branch that used to drop such frames silently.
    #[derive(Default)]
    struct AlternatingNoFace {
        n: usize,
    }
    impl EmbedSource for AlternatingNoFace {
        fn embed(&mut self, _frame: &Frame) -> Result<Option<(Vec<f32>, FrameMetrics)>, ApiError> {
            self.n += 1;
            if self.n.is_multiple_of(2) {
                Ok(None)
            } else {
                Ok(Some((vec![1.0; 8], MockEmbedSource::nominal_metrics(0.8))))
            }
        }
    }

    fn session_with(
        frames: Vec<Frame>,
        embed: Box<dyn EmbedSource>,
        max_reservoir: usize,
    ) -> EnrollmentCapture {
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(ReplaySource::new(frames))),
            Some(embed),
            max_reservoir,
        )
    }

    #[test]
    fn accepted_count_keeps_rising_after_the_reservoir_fills() {
        // Ascending luminance => strictly non-decreasing quality, so every
        // frame past the 4th evicts a worse candidate and is genuinely
        // accepted. Before the fix `frames_accepted` was `reservoir_len()`,
        // which freezes at the cap and reports every later frame as rejected.
        let mut s = session_with_frames(12, 4);
        for _ in 0..12 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        assert_eq!(snap.frames_captured, 12);
        assert!(
            snap.frames_accepted > 4,
            "accepted froze at the reservoir cap: {}",
            snap.frames_accepted
        );
        assert_eq!(
            snap.frames_captured,
            snap.frames_accepted + snap.frames_rejected,
            "every seen frame is either accepted or rejected for a stated reason"
        );
    }

    #[test]
    fn no_face_frames_are_counted_not_silently_dropped() {
        let frames: Vec<Frame> = (0..10).map(|_| grey_frame(130, 8, 8)).collect();
        let mut s = session_with(frames, Box::new(AlternatingNoFace::default()), 100);
        for _ in 0..10 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        assert_eq!(snap.frames_captured, 10);
        assert_eq!(snap.rejected_no_face, 5, "no-face frames must be counted");
        assert_eq!(snap.frames_accepted, 5);
        assert_eq!(snap.frames_rejected, 5);
        assert_eq!(
            snap.frames_captured,
            snap.frames_accepted + snap.frames_rejected
        );
    }

    #[test]
    fn frames_below_the_retained_floor_are_counted_as_such() {
        // Descending luminance away from the ideal => descending quality, so
        // once the reservoir is full nothing beats the worst retained
        // candidate and every later frame is genuinely rejected. The steps
        // are small: a frame less than half as bright as the ones before it
        // would be taken for the unlit half of a strobe and passed over.
        let frames: Vec<Frame> = (0..10)
            .map(|i| grey_frame(130 - (i as u8 * 5), 8, 8))
            .collect();
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 3);
        for _ in 0..10 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        assert_eq!(snap.frames_captured, 10);
        assert_eq!(
            snap.frames_accepted, 3,
            "only the first three were admitted"
        );
        assert_eq!(snap.rejected_below_floor, 7);
        assert_eq!(snap.rejected_no_face, 0);
        assert_eq!(
            snap.frames_captured,
            snap.frames_accepted + snap.frames_rejected
        );
    }

    #[test]
    fn counters_survive_a_stop_resume_cycle() {
        let mut s = session_with_frames(10, 100);
        for _ in 0..4 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        let mid = s.snapshot();
        s.resume().unwrap();
        for _ in 0..4 {
            s.pump().unwrap();
        }
        let end = s.snapshot();
        assert_eq!(mid.frames_accepted, 4);
        assert_eq!(
            end.frames_accepted, 8,
            "counters are monotonic across resume"
        );
        assert_eq!(
            end.frames_captured,
            end.frames_accepted + end.frames_rejected
        );
    }

    #[test]
    fn review_reports_the_same_accepted_count_as_progress() {
        let mut s = session_with_frames(12, 4);
        for _ in 0..12 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        s.stop().unwrap();
        let review = s.review_snapshot().unwrap();
        assert_eq!(
            review.frames_accepted, snap.frames_accepted,
            "capture screen and review screen disagree under the same label"
        );
    }

    #[test]
    fn pump_without_capture_errors() {
        let mut s = EnrollmentCapture::new(1000, 1000, ":1.42".into(), "a".into(), None, None, 10);
        assert!(matches!(s.pump(), Err(ApiError::State(_))));
    }

    /// Issue #44, measured on the reference camera: its firmware lights the
    /// emitter on every other frame. The unlit half has no face in it by
    /// construction, and each one used to be measured, counted as rejected
    /// and reported to the wizard as "no face" — 81 % of all progress reports
    /// in a two-minute scan said "Center your face, 0 %".
    #[test]
    fn unlit_strobe_frames_are_passed_over() {
        let frames: Vec<Frame> = (0..8)
            .map(|i| grey_frame(if i % 2 == 0 { 180 } else { 1 }, 8, 8))
            .collect();
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 100);

        for n in 1..=4 {
            let snapshot = s.pump().unwrap().expect("a lit frame");
            assert!(
                snapshot.metrics.is_some(),
                "pump {n} must report a lit frame"
            );
        }
        assert!(s.pump().unwrap().is_none(), "all eight frames consumed");
        assert_eq!(s.total_seen(), 4, "only lit frames are measured");
        assert_eq!(s.frames_rejected(), 0, "an unlit frame is not a rejection");
    }

    /// The same strobe, starting on the unlit frame: which half comes first
    /// is chance, and frame parity says nothing reliable about it.
    #[test]
    fn it_does_not_matter_which_half_of_the_strobe_comes_first() {
        let frames: Vec<Frame> = (0..9)
            .map(|i| grey_frame(if i % 2 == 0 { 1 } else { 180 }, 8, 8))
            .collect();
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 100);

        // The very first frame is unlit, and there is nothing yet to compare
        // it with: it is measured. From the first lit frame on, unlit ones
        // are passed over.
        while s.pump().unwrap().is_some() {}
        assert_eq!(
            s.total_seen(),
            5,
            "the leading unlit frame and four lit ones"
        );
    }

    /// A scene that really is dark — the emitter failed, the lens is covered
    /// — must still be measured, so that the wizard can say so. Passing over
    /// is for frames much darker than the ones around them, and even then
    /// only a few in a row.
    #[test]
    fn a_scene_that_stays_dark_is_still_measured() {
        let mut frames = vec![grey_frame(180, 8, 8)];
        frames.extend((0..40).map(|_| grey_frame(1, 8, 8)));
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 100);

        let mut pumps = 0;
        while s.pump().unwrap().is_some() {
            pumps += 1;
        }
        assert!(
            s.total_seen() >= 10,
            "a run of dark frames must keep being measured, got {} of 41",
            s.total_seen()
        );
        assert_eq!(
            pumps,
            s.total_seen(),
            "every pump that returns measured a frame"
        );
    }

    // ---- Preview for the person enrolling (issue #47) ----

    /// A grey frame whose sample at `(x, y)` is `sample(x, y)`.
    fn drawn_frame(w: u32, h: u32, sample: impl Fn(u32, u32) -> u8) -> Frame {
        let mut frame = grey_frame(0, w, h);
        frame.data = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| sample(x, y))
            .collect();
        frame
    }

    /// The reference camera delivers 640x360. Half of that each way is the
    /// documented preview: every sample the mean of a 2x2 square.
    #[test]
    fn the_preview_is_the_measured_frame_at_half_size() {
        // Each 2x2 square holds `base, base + 2` twice, so its mean is
        // `base + 1`, and `base` says which square it is.
        let frame = drawn_frame(640, 360, |x, y| {
            ((x / 2 + y / 2) % 200) as u8 + (x % 2) as u8 * 2
        });
        let mut s = session_with(vec![frame], Box::new(MockEmbedSource::new(8)), 10);
        assert_eq!(s.preview(), None, "nothing to show before the first frame");

        s.pump().unwrap().expect("one frame");

        let preview = s.preview().expect("a preview of the measured frame");
        assert_eq!((preview.width, preview.height), (320, 180));
        assert_eq!(preview.pixels.len(), 320 * 180);
        for (x, y) in [
            (0u32, 0u32),
            (1, 0),
            (0, 1),
            (319, 0),
            (160, 90),
            (319, 179),
        ] {
            assert_eq!(
                preview.pixels[(y * 320 + x) as usize],
                ((x + y) % 200) as u8 + 1,
                "sample ({x}, {y})"
            );
        }
    }

    #[test]
    fn the_preview_is_never_longer_than_its_limit_on_either_side() {
        let sizes = [
            // (frame, preview)
            ((640, 360), (320, 180)),
            ((1280, 720), (320, 180)),
            ((640, 480), (320, 240)),
            ((480, 640), (240, 320)),
            // Not a multiple of the limit: the factor is rounded up, and the
            // columns that do not fill a square are left off.
            ((641, 360), (213, 120)),
            // Small enough already: passed on as it is.
            ((320, 240), (320, 240)),
            ((8, 8), (8, 8)),
        ];
        for ((w, h), expected) in sizes {
            let preview = PreviewFrame::from_frame(&grey_frame(77, w, h))
                .unwrap_or_else(|| panic!("{w}x{h} must have a preview"));
            assert_eq!((preview.width, preview.height), expected, "{w}x{h}");
            assert!(preview.width <= PREVIEW_MAX_SIDE && preview.height <= PREVIEW_MAX_SIDE);
            assert_eq!(
                preview.pixels,
                vec![77; (expected.0 * expected.1) as usize],
                "the mean of equal samples is that sample ({w}x{h})"
            );
        }
    }

    /// Averaging rounds to the nearest value rather than down, so a picture
    /// does not get darker for being shrunk.
    #[test]
    fn shrinking_rounds_to_the_nearest_grey() {
        // 2x2 squares of 0, 0, 0, 255 and of 255, 255, 255, 0.
        let frame = drawn_frame(640, 2, |x, y| {
            let corner = x % 2 == 1 && y == 1;
            if (x / 2) % 2 == 0 {
                u8::from(corner) * 255
            } else {
                u8::from(!corner) * 255
            }
        });
        let preview = PreviewFrame::from_frame(&frame).expect("preview");
        assert_eq!((preview.width, preview.height), (320, 1));
        assert_eq!(&preview.pixels[..2], &[64, 191], "63.75 and 191.25");
    }

    /// Only what enrollment measures is shown. Anything else has no preview
    /// rather than a reinterpreted one.
    #[test]
    fn a_frame_that_is_not_plain_grey_has_no_preview() {
        let mut yuyv = grey_frame(90, 8, 8);
        yuyv.format = PixFmt::Yuyv;
        yuyv.data = vec![90; 128];
        assert_eq!(PreviewFrame::from_frame(&yuyv), None);

        let mut short = grey_frame(90, 8, 8);
        short.data.truncate(60);
        assert_eq!(PreviewFrame::from_frame(&short), None);

        assert_eq!(PreviewFrame::from_frame(&grey_frame(90, 0, 0)), None);
        // One sample high and far wider than the limit: no row survives.
        assert_eq!(PreviewFrame::from_frame(&grey_frame(90, 2000, 1)), None);
    }

    /// The unlit half of the strobe is black, and showing it would make the
    /// picture flicker between the person and nothing. The preview is the
    /// frame `pump` measured, so it only ever shows a lit one.
    #[test]
    fn the_preview_shows_lit_frames_only() {
        // Lit frames 180, 181, … with an unlit one after each.
        let frames: Vec<Frame> = (0..8)
            .map(|i| grey_frame(if i % 2 == 0 { 180 + i / 2 } else { 1 }, 8, 8))
            .collect();
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 100);

        for lit in 0..4u8 {
            s.pump().unwrap().expect("a lit frame");
            let preview = s.preview().expect("a preview");
            assert_eq!(
                preview.pixels,
                vec![180 + lit; 64],
                "pump {} must show the lit frame it measured",
                lit + 1
            );
        }
    }

    /// The preview matters most when the detector finds nobody: it is how
    /// the person sees that they are out of the picture.
    #[test]
    fn a_frame_with_no_face_in_it_is_shown_all_the_same() {
        let frames = vec![grey_frame(120, 8, 8), grey_frame(140, 8, 8)];
        let mut s = session_with(frames, Box::new(AlternatingNoFace::default()), 100);

        s.pump().unwrap();
        s.pump().unwrap();

        assert_eq!(s.snapshot().rejected_no_face, 1, "the second frame");
        assert_eq!(s.preview().expect("a preview").pixels, vec![140; 64]);
    }

    #[test]
    fn the_preview_is_gone_when_capturing_stops_and_back_when_it_resumes() {
        let mut s = session_with_frames(10, 100);
        let slot = s.preview_slot();
        s.pump().unwrap();
        assert!(s.preview().is_some());
        assert_eq!(slot.get(), s.preview(), "both handles see the same frame");

        s.stop().unwrap();
        assert_eq!(s.preview(), None, "stopped: nothing to show");
        assert_eq!(slot.get(), None);

        s.resume().unwrap();
        assert_eq!(s.preview(), None, "resumed, but no frame measured yet");
        s.pump().unwrap();
        assert!(slot.get().is_some());
    }

    #[test]
    fn the_preview_is_gone_after_cancel() {
        let mut s = session_with_frames(10, 100);
        let slot = s.preview_slot();
        s.pump().unwrap();
        assert!(slot.get().is_some());

        s.cancel();

        assert_eq!(s.preview(), None);
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn the_preview_is_gone_after_finish() {
        let mut s = session_with_frames(10, 100);
        let slot = s.preview_slot();
        for _ in 0..5 {
            s.pump().unwrap();
        }
        assert!(slot.get().is_some());
        s.stop().unwrap();
        s.finish().unwrap();

        assert_eq!(s.preview(), None);
        assert_eq!(slot.get(), None);
    }

    /// The service keeps a handle on the slot. A session that goes away
    /// without being stopped must not leave its last frame behind in it.
    #[test]
    fn the_preview_is_gone_when_the_session_is_dropped() {
        let mut s = session_with_frames(10, 100);
        let slot = s.preview_slot();
        s.pump().unwrap();
        assert!(slot.get().is_some());

        drop(s);

        assert_eq!(slot.get(), None);
    }

    /// A source that has run out is not capturing any more: its last frame
    /// is not a picture of now.
    #[test]
    fn the_preview_is_gone_when_the_source_runs_out() {
        let mut s = session_with_frames(2, 100);
        s.pump().unwrap();
        s.pump().unwrap();
        assert!(s.preview().is_some());

        assert!(s.pump().unwrap().is_none(), "source exhausted");

        assert_eq!(s.preview(), None);
    }

    /// Nothing of the picture may reach a log line.
    #[test]
    fn debug_output_of_a_preview_holds_none_of_the_picture() {
        let preview = PreviewFrame::from_frame(&grey_frame(201, 8, 8)).expect("preview");
        let printed = format!("{preview:?}");
        assert!(printed.contains("width: 8"), "{printed}");
        assert!(!printed.contains("201"), "{printed}");
    }

    /// Measures every frame as a good one, with the head turned by the next
    /// yaw of a list (the last yaw repeats). `band` sets the quality.
    struct TurningHead {
        yaws: Vec<f32>,
        band: f32,
        n: usize,
    }

    impl TurningHead {
        fn new(yaws: Vec<f32>) -> Self {
            Self {
                yaws,
                band: 0.8,
                n: 0,
            }
        }
    }

    impl EmbedSource for TurningHead {
        fn embed(&mut self, _frame: &Frame) -> Result<Option<(Vec<f32>, FrameMetrics)>, ApiError> {
            let yaw = self.yaws[self.n.min(self.yaws.len() - 1)];
            self.n += 1;
            let mut metrics = MockEmbedSource::nominal_metrics(self.band);
            metrics.yaw_deg = yaw;
            Ok(Some((vec![1.0; 8], metrics)))
        }
    }

    fn steady_frames(n: usize) -> Vec<Frame> {
        (0..n).map(|_| grey_frame(120, 8, 8)).collect()
    }

    /// Issue #44: "Angle variety" was the mean distance between the kept
    /// embeddings. For one person that is a few percent whatever they do —
    /// the owner never saw it above 5 — so the meter could not fill and the
    /// "complete" cue behind it could not fire. It now counts head turns:
    /// five of them by yaw, each full at a handful of kept frames. Looking
    /// straight ahead is one of the five.
    #[test]
    fn looking_straight_ahead_is_a_fifth_of_the_variety() {
        let mut s = session_with(
            steady_frames(60),
            Box::new(TurningHead::new(vec![0.0])),
            100,
        );
        s.pump_until_exhausted_for_test();
        assert_eq!(s.diversity_percent(), 20);
    }

    #[test]
    fn turning_the_head_both_ways_fills_the_variety() {
        let mut yaws = Vec::new();
        let mut seen = Vec::new();
        for yaw in [0.0, -14.0, 14.0, -30.0, 30.0] {
            yaws.extend(std::iter::repeat_n(yaw, 10));
        }
        let mut s = session_with(steady_frames(50), Box::new(TurningHead::new(yaws)), 100);
        for _ in 0..5 {
            for _ in 0..10 {
                s.pump().unwrap();
            }
            seen.push(s.diversity_percent());
        }
        assert_eq!(
            seen,
            [20, 40, 60, 80, 100],
            "one step for each new head turn"
        );
    }

    /// The reservoir keeps the best frames, and the best frames are frontal:
    /// a person who starts by looking at the camera filled it with frontal
    /// frames, after which every frame with the head turned lost to them
    /// (live: 183 kept after 28 s, 190 after 120 s). A head turn the
    /// reservoir has little of now takes a place from the one it has most
    /// of.
    #[test]
    fn a_reservoir_full_of_frontal_frames_makes_room_for_a_turned_head() {
        let mut yaws = vec![0.0; 10];
        yaws.extend([25.0; 4]);
        let mut s = session_with(steady_frames(14), Box::new(TurningHead::new(yaws)), 10);
        for _ in 0..10 {
            s.pump().unwrap();
        }
        assert_eq!(
            s.reservoir_len(),
            10,
            "precondition: full of frontal frames"
        );
        assert_eq!(s.diversity_percent(), 20);

        for _ in 0..4 {
            s.pump().unwrap();
        }
        let snap = s.snapshot();
        assert_eq!(s.reservoir_len(), 10, "the reservoir does not grow");
        assert_eq!(snap.frames_accepted, 14, "the turned frames were kept");
        assert_eq!(snap.rejected_below_floor, 0);
        assert_eq!(s.diversity_percent(), 40, "front and far right");
    }

    /// Making room is for frames worth keeping. A poor frame does not push a
    /// good one out just because the head is turned in it.
    #[test]
    fn a_poor_frame_does_not_take_a_good_ones_place_for_being_turned() {
        let mut embed = TurningHead::new({
            let mut yaws = vec![0.0; 10];
            yaws.push(25.0);
            yaws
        });
        embed.band = 0.8;
        let mut s = session_with(steady_frames(10), Box::new(embed), 10);
        for _ in 0..10 {
            s.pump().unwrap();
        }

        // One more frame, turned, and measured as a poor one.
        let mut poor = MockEmbedSource::nominal_metrics(0.05);
        poor.yaw_deg = 25.0;
        assert!(
            u32::from(quality_percent_of(&poor)) <= observation::QUALITY_LOW_MAX,
            "fixture: the frame must rate as low quality"
        );
        s.offer_for_test(vec![1.0; 8], poor);

        assert_eq!(s.snapshot().rejected_below_floor, 1);
        assert_eq!(s.diversity_percent(), 20, "still only frontal frames");
    }

    // ---- What is stored, by head turn (issue #61) ----

    /// A session with no camera, for offering measured frames to directly.
    fn bare_session(max_reservoir: usize) -> EnrollmentCapture {
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            None,
            None,
            max_reservoir,
        )
    }

    /// A good frontal frame's measurements with the head turned by `yaw`.
    /// `band` sets the rating: 0.8 is a good frame, 0.05 one rated low.
    fn turned(yaw: f32, band: f32) -> FrameMetrics {
        let mut metrics = MockEmbedSource::nominal_metrics(band);
        metrics.yaw_deg = yaw;
        metrics
    }

    /// Keep a frame whose embedding says which frame it is: the yaw it was
    /// measured at and a serial number, on top of a direction all of them
    /// share.
    fn keep(s: &mut EnrollmentCapture, yaw: f32, band: f32) {
        let serial = s.total_seen() as f32;
        s.offer_for_test(vec![1.0, yaw / 1000.0, serial / 1e6], turned(yaw, band));
    }

    fn stored(s: &mut EnrollmentCapture) -> FinishedCapture {
        s.stop().unwrap();
        s.templates_for_commit().unwrap()
    }

    /// How many of the stored templates show each head turn, far left to
    /// far right.
    fn turns_of(finished: &FinishedCapture) -> [usize; POSE_BINS] {
        let mut turns = [0; POSE_BINS];
        for t in &finished.templates {
            turns[pose_bin(t.vector[1] * 1000.0)] += 1;
        }
        turns
    }

    /// One yaw inside each head turn, far left to far right.
    const TURN_YAWS: [f32; POSE_BINS] = [-28.0, -14.0, 0.0, 14.0, 28.0];

    /// The reservoir is balanced over the head turns on purpose. Picking
    /// from it by how unlike the embeddings are took the frames least like
    /// the best one — the far turns — so the stored templates leaned to the
    /// edges. Half of what is stored now looks at the camera, and each other
    /// turn has one.
    #[test]
    fn a_balanced_reservoir_is_stored_as_four_frontal_and_one_of_each_turn() {
        let mut s = bare_session(100);
        for yaw in TURN_YAWS {
            for _ in 0..12 {
                keep(&mut s, yaw, 0.8);
            }
        }
        let finished = stored(&mut s);
        assert_eq!(finished.templates.len(), 8);
        assert_eq!(turns_of(&finished), [1, 1, 4, 1, 1]);
        assert!(finished.templates[0].is_anchor);
        assert_eq!(
            pose_bin(finished.templates[0].vector[1] * 1000.0),
            POSE_FRONT_BIN,
            "the anchor looks at the camera"
        );
    }

    /// A head that never turned: every place goes to the front.
    #[test]
    fn a_frontal_reservoir_is_stored_as_eight_frontal() {
        let mut s = bare_session(100);
        for _ in 0..20 {
            keep(&mut s, 0.0, 0.8);
        }
        assert_eq!(turns_of(&stored(&mut s)), [0, 0, 8, 0, 0]);
    }

    /// A turn with nothing kept gives its place to the front.
    #[test]
    fn an_empty_turns_place_goes_to_the_front() {
        let mut s = bare_session(100);
        for (yaw, n) in [(0.0, 10), (-14.0, 3), (14.0, 3)] {
            for _ in 0..n {
                keep(&mut s, yaw, 0.8);
            }
        }
        assert_eq!(turns_of(&stored(&mut s)), [0, 1, 6, 1, 0]);
    }

    /// What the front cannot fill goes to the turns that have frames, the
    /// ones nearest the front first.
    #[test]
    fn places_the_front_cannot_fill_go_to_the_turns_that_have_frames() {
        let mut s = bare_session(100);
        keep(&mut s, 0.0, 0.8);
        for yaw in [-28.0, -14.0, 14.0, 28.0] {
            for _ in 0..4 {
                keep(&mut s, yaw, 0.8);
            }
        }
        assert_eq!(turns_of(&stored(&mut s)), [2, 2, 1, 2, 1]);

        let mut s = bare_session(100);
        for (yaw, n) in [(0.0, 3), (-14.0, 6)] {
            for _ in 0..n {
                keep(&mut s, yaw, 0.8);
            }
        }
        assert_eq!(turns_of(&stored(&mut s)), [0, 5, 3, 0, 0]);
    }

    /// Fewer frames than places: all of them are stored, whatever they show.
    #[test]
    fn a_sparse_reservoir_is_stored_whole() {
        let mut s = bare_session(100);
        for (yaw, n) in [(0.0, 2), (-14.0, 1), (28.0, 3)] {
            for _ in 0..n {
                keep(&mut s, yaw, 0.8);
            }
        }
        let finished = stored(&mut s);
        assert_eq!(finished.templates.len(), 6);
        assert_eq!(turns_of(&finished), [0, 1, 2, 0, 3]);
    }

    /// Within a turn the best-rated frames are the ones stored.
    #[test]
    fn the_best_rated_frames_of_a_turn_are_stored() {
        let mut s = bare_session(100);
        for band in [0.90, 0.40, 0.80, 0.70, 0.60, 0.85] {
            keep(&mut s, 0.0, band);
        }
        for yaw in [-28.0, -14.0, 14.0, 28.0] {
            keep(&mut s, yaw, 0.5);
            keep(&mut s, yaw, 0.8);
        }
        let finished = stored(&mut s);
        assert_eq!(turns_of(&finished), [1, 1, 4, 1, 1]);

        let rating = |band: f32| f32::from(quality_percent_of(&turned(0.0, band))) / 100.0;
        let mut frontal: Vec<f32> = finished
            .templates
            .iter()
            .filter(|t| pose_bin(t.vector[1] * 1000.0) == POSE_FRONT_BIN)
            .map(|t| t.quality)
            .collect();
        frontal.sort_by(f32::total_cmp);
        assert_eq!(
            frontal,
            [rating(0.70), rating(0.80), rating(0.85), rating(0.90)],
            "the four best frontal frames"
        );
        assert!(
            finished.templates.iter().all(|t| t.quality >= rating(0.70)),
            "and the better frame of each other turn"
        );
        assert_eq!(finished.templates[0].quality, rating(0.90), "best first");
    }

    /// No frame rated low is stored while a better one is to be had: a turn
    /// that has only poor frames counts as empty.
    #[test]
    fn a_frame_rated_low_is_not_stored_while_a_better_one_exists() {
        let low = turned(-28.0, 0.05);
        assert!(
            u32::from(quality_percent_of(&low)) <= observation::QUALITY_LOW_MAX,
            "fixture: the frame must rate as low quality"
        );

        let mut s = bare_session(100);
        for _ in 0..6 {
            keep(&mut s, -28.0, 0.05);
        }
        for yaw in [-14.0, 0.0, 14.0, 28.0] {
            for _ in 0..6 {
                keep(&mut s, yaw, 0.8);
            }
        }
        let finished = stored(&mut s);
        assert_eq!(turns_of(&finished), [0, 1, 5, 1, 1]);
        assert!(finished
            .templates
            .iter()
            .all(|t| t.quality * 100.0 > observation::QUALITY_LOW_MAX as f32));

        // The front itself short of good frames: its places go to good
        // frames of other turns before any poor frontal one is stored.
        let mut s = bare_session(100);
        for band in [0.8, 0.8, 0.05, 0.05, 0.05, 0.05] {
            keep(&mut s, 0.0, band);
        }
        for yaw in [-28.0, -14.0, 14.0, 28.0] {
            for _ in 0..5 {
                keep(&mut s, yaw, 0.8);
            }
        }
        let finished = stored(&mut s);
        assert_eq!(turns_of(&finished), [1, 2, 2, 2, 1]);
        assert!(finished
            .templates
            .iter()
            .all(|t| t.quality * 100.0 > observation::QUALITY_LOW_MAX as f32));
    }

    /// Poor frames are still stored when there is nothing else: the floor
    /// orders what is taken, it does not refuse a scan.
    #[test]
    fn frames_rated_low_are_stored_when_nothing_better_exists() {
        let mut s = bare_session(100);
        for _ in 0..3 {
            keep(&mut s, 0.0, 0.8);
        }
        for _ in 0..10 {
            keep(&mut s, 14.0, 0.05);
        }
        let finished = stored(&mut s);
        assert_eq!(finished.templates.len(), 8);
        assert_eq!(turns_of(&finished), [0, 0, 3, 5, 0]);
        assert!(
            finished.templates[..3]
                .iter()
                .all(|t| t.quality * 100.0 > observation::QUALITY_LOW_MAX as f32),
            "the good frames first"
        );
    }

    /// Among equally rated frames of a turn the ones that differ are
    /// preferred: nine copies of one view and three other views of the same
    /// rating are stored as all four views, not as eight copies.
    #[test]
    fn among_equally_rated_frames_the_ones_that_differ_are_stored() {
        let mut s = bare_session(100);
        let views = [
            vec![1.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.0, 1.0, 0.0],
            vec![0.0, 0.0, 0.0, 1.0],
        ];
        for _ in 0..9 {
            s.offer_for_test(views[0].clone(), turned(0.0, 0.8));
        }
        for view in &views[1..] {
            s.offer_for_test(view.clone(), turned(0.0, 0.8));
        }
        let finished = stored(&mut s);
        assert_eq!(finished.templates.len(), 8);
        for view in &views {
            assert!(
                finished.templates.iter().any(|t| &t.vector == view),
                "view {view:?} must be among the stored templates"
            );
        }
    }

    // ---- Review guidance by the same rule as the capture screen ----

    /// A scan that did what the meter asked — every head turn, none past
    /// the wanted range — must be able to end as "looking good".
    #[test]
    fn a_scan_of_every_wanted_head_turn_reviews_as_looking_good() {
        let mut s = bare_session(100);
        for yaw in [-30.0, -14.0, 0.0, 14.0, 30.0] {
            for _ in 0..8 {
                keep(&mut s, yaw, 0.95);
            }
        }
        s.stop().unwrap();
        let review = s.review_snapshot().unwrap();
        assert_eq!(review.diversity_percent, 100);
        assert_eq!(review.guidance, "looking_good");
    }

    /// The review judges each kept frame the way the capture screen judged
    /// it, and reports the mean of that. It used to average the angles
    /// first: half the frames turned past the limit and half frontal made a
    /// mean angle inside the wanted range, and so a spotless pose.
    #[test]
    fn the_review_counts_a_frame_turned_too_far_as_turned_too_far() {
        let mut s = bare_session(100);
        for yaw in [0.0, 44.0] {
            for _ in 0..5 {
                keep(&mut s, yaw, 0.95);
            }
        }
        s.stop().unwrap();
        let review = s.review_snapshot().unwrap();
        assert_ne!(
            review.guidance, "looking_good",
            "half of the kept frames are turned too far to be of use"
        );
        assert_eq!(review.guidance, "capturing");
    }

    // ---- Angle variety of a reservoir too small for every turn ----

    /// A reservoir of three cannot hold one frame of each of five turns, so
    /// "all five" was out of its reach and the meter stopped at 60. It is
    /// full when every frame it can hold shows another turn.
    #[test]
    fn a_reservoir_smaller_than_the_turns_can_still_fill_the_variety() {
        let mut s = bare_session(3);
        keep(&mut s, 0.0, 0.8);
        assert_eq!(s.diversity_percent(), 33);
        keep(&mut s, 14.0, 0.8);
        assert_eq!(s.diversity_percent(), 67);
        keep(&mut s, 28.0, 0.8);
        assert_eq!(s.diversity_percent(), 100);

        let mut still = bare_session(3);
        for _ in 0..3 {
            keep(&mut still, 0.0, 0.8);
        }
        assert_eq!(still.diversity_percent(), 33, "one turn of the three");
    }

    /// From five up the reservoir holds every turn, and nothing changes:
    /// a fifth for each.
    #[test]
    fn a_reservoir_that_holds_every_turn_counts_fifths() {
        for max in [5, 7, 10, 100] {
            let mut s = bare_session(max);
            keep(&mut s, 0.0, 0.8);
            let first = s.diversity_percent();
            assert!(first <= 20, "reservoir of {max}: {first}");
            for yaw in TURN_YAWS {
                for _ in 0..POSE_BIN_TARGET {
                    keep(&mut s, yaw, 0.8);
                }
            }
            assert_eq!(s.diversity_percent(), 100, "reservoir of {max}");
        }
    }

    // ---- The strobe gate after a drop in brightness ----

    /// The picture gets ten times darker at once (the person leans back,
    /// exposure steps down). The lit frames are then less than half as
    /// bright as the gate remembers and are passed over with the unlit ones;
    /// after three in a row the fourth frame is measured whatever it is,
    /// and on a two-frame strobe the fourth is the unlit half every time.
    /// The gate used to learn nothing from that frame, so the session
    /// measured black frames for more than a second, until the remembered
    /// level had decayed. It now takes the forced frame as the new level.
    #[test]
    fn the_strobe_gate_finds_the_lit_frames_again_after_a_tenfold_drop() {
        let mut frames = Vec::new();
        for _ in 0..10 {
            frames.push(grey_frame(200, 8, 8));
            frames.push(grey_frame(2, 8, 8));
        }
        for _ in 0..30 {
            frames.push(grey_frame(20, 8, 8));
            frames.push(grey_frame(0, 8, 8));
        }
        let mut s = session_with(frames, Box::new(MockEmbedSource::new(8)), 100);
        for _ in 0..10 {
            s.pump().unwrap().expect("a frame");
            assert_eq!(s.preview().expect("preview").pixels[0], 200);
        }

        // After the drop: what each pump measured, by its brightness.
        let mut measured = Vec::new();
        while s.pump().unwrap().is_some() {
            measured.push(s.preview().expect("preview").pixels[0]);
        }
        let unlit = measured.iter().filter(|&&luma| luma == 0).count();
        assert!(
            unlit <= 1,
            "at most the one frame the gate learns from is an unlit one, got {unlit}: \
             {measured:?}"
        );
        assert!(
            measured.iter().filter(|&&luma| luma == 20).count() >= 25,
            "the lit frames at the new brightness are measured: {measured:?}"
        );
    }

    fn session_with_frames(n: u32, max_reservoir: usize) -> EnrollmentCapture {
        let frames: Vec<Frame> = (0..n).map(|i| grey_frame(110 + (i as u8), 8, 8)).collect();
        let capture = Box::new(ReplaySource::new(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            max_reservoir,
        )
    }

    #[test]
    fn stop_transitions_to_stopped_and_retains_reservoir() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        assert_eq!(s.phase(), CapturePhase::Stopped);
        assert_eq!(s.reservoir_len(), 5, "reservoir retained after stop");
    }

    #[test]
    fn stop_is_idempotent() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        assert_eq!(s.phase(), CapturePhase::Stopped);
        s.stop().unwrap();
        assert_eq!(s.phase(), CapturePhase::Stopped);
    }

    #[test]
    fn stop_from_non_capturing_fails() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        s.finish().unwrap();
        let err = s.stop().unwrap_err();
        assert!(matches!(err, ApiError::State(_)));
        assert_eq!(s.phase(), CapturePhase::Finished, "state unchanged");
    }

    #[test]
    fn resume_transitions_to_capturing() {
        let mut s = session_with_frames(10, 100);
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        s.resume().unwrap();
        assert_eq!(s.phase(), CapturePhase::Capturing);
        assert_eq!(s.reservoir_len(), 3, "reservoir preserved across resume");
    }

    #[test]
    fn resume_from_non_stopped_fails() {
        let mut s = session_with_frames(5, 100);
        s.pump().unwrap();
        let err = s.resume().unwrap_err();
        assert!(matches!(err, ResumeError::Refused(ApiError::State(_))));
        assert_eq!(s.phase(), CapturePhase::Capturing, "state unchanged");

        s.stop().unwrap();
        s.finish().unwrap();
        let err = s.resume().unwrap_err();
        assert!(matches!(err, ResumeError::Refused(ApiError::State(_))));
    }

    /// A camera that cannot be started while `busy` says so: the one a
    /// stopped session finds when an authentication has taken it meanwhile.
    struct ContendedSource {
        inner: ReplaySource,
        busy: Arc<std::sync::atomic::AtomicBool>,
    }

    impl CaptureSource for ContendedSource {
        fn caps(&self) -> SourceCaps {
            self.inner.caps()
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CaptureError::Busy(
                    "in use by another program (V4L2 VIDIOC_REQBUFS returned EBUSY)".into(),
                ));
            }
            self.inner.start()
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            self.inner.next_frame()
        }
        fn stop(&mut self) {
            self.inner.stop();
        }
    }

    /// Since #59 a stopped session gives the camera up, so a resume can
    /// find it with somebody else. That is not a fault of the session and
    /// passes: it is told apart from every other refusal, the session stays
    /// stopped with what it has, and the same resume works once the camera
    /// is free.
    #[test]
    fn a_resume_that_finds_the_camera_busy_says_so_and_can_be_tried_again() {
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i, 8, 8)).collect();
        let mut s = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(ContendedSource {
                inner: ReplaySource::new(frames),
                busy: Arc::clone(&busy),
            })),
            Some(Box::new(MockEmbedSource::new(8))),
            100,
        );
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.stop().unwrap();

        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = s.resume().unwrap_err();
        assert!(
            matches!(err, ResumeError::CameraBusy(ref detail) if detail.contains("EBUSY")),
            "a busy camera must not come back as any other refusal: {err:?}"
        );
        assert_eq!(s.phase(), CapturePhase::Stopped, "still stopped");
        assert_eq!(s.reservoir_len(), 3, "with what it had gathered");
        assert!(s.review_snapshot().is_ok(), "and still reviewable");

        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        s.resume().expect("the camera is free again");
        assert_eq!(s.phase(), CapturePhase::Capturing);
        s.pump().unwrap().expect("a frame");
        assert_eq!(s.reservoir_len(), 4);
    }

    #[test]
    fn review_snapshot_in_stopped_returns_summary() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        let review = s.review_snapshot().unwrap();
        assert_eq!(review.frames_accepted, 5);
        assert!(review.ready_to_save, "5 >= MIN_CANDIDATES(3)");
        assert!(review.quality_percent <= 100);
        assert!(review.diversity_percent <= 100);
        assert!(!review.guidance.is_empty());
    }

    #[test]
    fn review_snapshot_in_non_stopped_fails() {
        let mut s = session_with_frames(5, 100);
        s.pump().unwrap();
        let err = s.review_snapshot().unwrap_err();
        assert!(matches!(err, ApiError::State(_)));
    }

    #[test]
    fn finish_from_stopped_commits_and_zeroizes() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        s.stop().unwrap();
        let finished = s.finish().unwrap();
        assert!(!finished.templates.is_empty());
        assert_eq!(s.phase(), CapturePhase::Finished);
        assert_eq!(s.reservoir_len(), 0, "reservoir zeroized after finish");
    }

    /// Issue #53: the templates can be had without ending the session, so
    /// that a save the store refuses does not cost the scan.
    #[test]
    fn templates_for_commit_leaves_the_stopped_session_as_it_is() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        s.stop().unwrap();
        let held = s.reservoir_len();

        let first = s.templates_for_commit().unwrap();
        let again = s.templates_for_commit().unwrap();

        assert!(!first.templates.is_empty());
        assert_eq!(s.phase(), CapturePhase::Stopped, "still stopped");
        assert_eq!(s.reservoir_len(), held, "reservoir intact");
        let vectors = |f: &FinishedCapture| -> Vec<Vec<f32>> {
            f.templates.iter().map(|t| t.vector.clone()).collect()
        };
        assert_eq!(
            vectors(&first),
            vectors(&again),
            "the same choice each time"
        );
        // And it is what finishing hands over.
        let finished = s.finish().unwrap();
        assert_eq!(vectors(&first), vectors(&finished));
        assert_eq!(first.quality_scalar, finished.quality_scalar);
    }

    #[test]
    fn templates_for_commit_from_capturing_fails() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        let err = s.templates_for_commit().unwrap_err();
        assert!(matches!(err, ApiError::State(_)));
        assert_eq!(s.phase(), CapturePhase::Capturing, "state unchanged");
    }

    #[test]
    fn finish_from_capturing_fails() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        let err = s.finish().unwrap_err();
        assert!(matches!(err, ApiError::State(_)));
        assert_eq!(s.phase(), CapturePhase::Capturing, "state unchanged");
        assert!(
            s.reservoir_len() > 0,
            "reservoir intact after failed finish"
        );
    }

    #[test]
    fn cancel_from_stopped_zeroizes() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        assert_eq!(s.reservoir_len(), 5);
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        assert_eq!(
            s.reservoir_len(),
            0,
            "retained reservoir zeroized on cancel"
        );
    }

    #[test]
    fn cancel_from_finished_transitions_to_cancelled() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        s.stop().unwrap();
        s.finish().unwrap();
        assert_eq!(s.phase(), CapturePhase::Finished);
        assert_eq!(s.reservoir_len(), 0);
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        assert_eq!(s.reservoir_len(), 0, "still zeroized");
    }

    #[test]
    fn resume_preserves_reservoir_across_stop_resume_cycle() {
        let mut s = session_with_frames(10, 100);
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        s.resume().unwrap();
        for _ in 0..3 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        assert_eq!(s.reservoir_len(), 8, "reservoir accumulated across cycle");
        let finished = s.finish().unwrap();
        assert!(
            !finished.templates.is_empty(),
            "templates reflect 8 candidates"
        );
    }

    #[test]
    fn full_lifecycle_capture_stop_review_resume_stop_commit() {
        let mut s = session_with_frames(15, 100);
        for _ in 0..10 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        let review = s.review_snapshot().unwrap();
        assert!(review.ready_to_save, "ready after 10 frames");
        s.resume().unwrap();
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.stop().unwrap();
        let finished = s.finish().unwrap();
        assert!(
            !finished.templates.is_empty(),
            "one durable profile with templates"
        );
        assert_eq!(s.phase(), CapturePhase::Finished);
        assert_eq!(s.reservoir_len(), 0);
    }

    #[test]
    fn commit_while_capturing_fails_without_persistence() {
        let mut s = session_with_frames(10, 100);
        s.pump_until_exhausted().unwrap();
        let err = s.finish().unwrap_err();
        assert!(matches!(err, ApiError::State(_)));
        assert_eq!(s.phase(), CapturePhase::Capturing, "no phase change");
        assert!(s.reservoir_len() > 0, "reservoir intact, no persistence");
    }

    #[test]
    fn resume_after_cancel_fails() {
        let mut s = session_with_frames(5, 100);
        for _ in 0..5 {
            s.pump().unwrap();
        }
        s.cancel();
        assert_eq!(s.phase(), CapturePhase::Cancelled);
        let err = s.resume().unwrap_err();
        assert!(matches!(err, ResumeError::Refused(ApiError::State(_))));
        assert_eq!(s.phase(), CapturePhase::Cancelled, "still cancelled");
        assert_eq!(s.reservoir_len(), 0, "no retained buffer");
    }
}
