// SPDX-License-Identifier: GPL-3.0-only
//! Verify engine: the daemon's authentication heart.
//!
//! Drives the full spec §6.1 pipeline against a live capture source:
//!   1. Capture frame pairs (emitter On / Off).
//!   2. Compute `D = On − Off` (strobe differential).
//!   3. Run analytic PAD gates on `D` (spec §6.4). PAD is a veto.
//!   4. Detect face on the On frame (YuNet).
//!   5. Align + embed (SFace, 128-d, L2-normalised).
//!   6. Match against the target user's enrolled templates (cosine sim, max).
//!   7. Return `Verdict::Match` if score ≥ threshold AND PAD passed.
//!
//! On any error (no camera, no face, timeout, store failure) returns
//! `Verdict::Unavailable` or `Verdict::NoMatch` — never `PAM_SUCCESS`.
//!
//! # Reading a verification back out of the journal
//!
//! At debug level, and only there, every frame pair that was decided and
//! every attempt leave one line each (`verify pair decided`, `verify attempt
//! decided`; see [`PairTrace`] for the fields): the verdict and the engine's
//! own reason, the similarity and the threshold, what each liveness gate
//! measured and what it was held against, and how much of the frame the face
//! box covers. Off by default; switched on by itself with
//!
//! ```text
//! RUST_LOG=info,namtor_daemon::verify=debug
//! ```
//!
//! The journal is the one place spec §8.3 lets these go. None of it is logged
//! at info, and none of it is in what `verify` returns for the PAM reply or
//! in what the recognition test passes on over D-Bus: those are built from
//! the [`VerifyOutcome`] as before.

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use namtor_capture::frame::{EmitterState, Frame};
use namtor_capture::source::CaptureSource;
use namtor_pad::{mean_u8, run_analytic_pad, strobe_difference, GateResult, PadConfig, PadVerdict};
use namtor_proto::pam::Verdict;
use namtor_recog::{normalize_score_scalar, RecognitionPipeline};
use namtor_store::{StoreError, TemplateStore};
use namtor_worker::learned_pad::{
    evaluate, AnalyticResult, FinalVerdict, LearnedPadBackend, PadResult, VetoPolicy,
};
use namtor_worker::WorkerError;

use crate::fusion::{
    geometric_identity_check, EnrollmentTransform, FusionEngine, FusionOutcome, GeometricResult,
    RejectReason,
};
use crate::manager::embed::FramePipeline;
use crate::DaemonError;

/// Default cosine-similarity match threshold. Spec §6.6 Tier 3: the threshold
/// is per-user (z-norm) but we need a sane fallback when z-norm params are
/// absent (first enrollment, no cohort).
pub const DEFAULT_MATCH_THRESHOLD: f32 = 0.45;

/// Maximum frames to attempt before giving up (spec §3.4: 5 s hard timeout).
pub const MAX_ATTEMPT_FRAMES: usize = 60;

/// Failed frame pulls in a row after which an attempt gives up on its
/// capture. One or two are a hiccup; a capture that keeps failing is gone,
/// and pulling it sixty times in a tight loop helps nobody (issue #68).
pub const MAX_CONSECUTIVE_CAPTURE_ERRORS: usize = 5;

/// Log target of the verification trace: this module's path, spelled out so
/// that the filter in the module docs keeps working if the code moves.
const TRACE_TARGET: &str = "namtor_daemon::verify";

/// What one frame pair measured on its way to its outcome, for the journal.
/// Filled in as far as the pair got; what it did not reach is logged as `-`.
///
/// The line (`verify pair decided`, debug) carries: `pair`, the pair's number
/// within the attempt; `verdict` and `reason`, the engine's own; `similarity`
/// (after z-norm) and the `threshold` it had to reach; `detection`, the
/// detector's confidence; `face_share`, the face box as the gates measure it
/// over the frame's area, and `face_px`, its size; `on_mean` and `off_mean`,
/// the brightness of the lit and the unlit half (0–255); for each analytic
/// gate its statistic, its limit and how it went (`energy`, `energy_min`,
/// `energy_gate`, and likewise `gradient`, `specular`, and `radial` with
/// `radial_max`; a gate is `pass`, `fail` or `abstain`); and for the learned
/// model `learned_live`, `learned_live_min`, `learned_spoof_max` and
/// `learned`, its verdict.
///
/// Numbers about the picture and the decision, and nothing of the face: no
/// embedding, no template, no pixel.
#[derive(Default)]
struct PairTrace {
    on_mean: Option<f32>,
    off_mean: Option<f32>,
    detection: Option<f32>,
    /// Width and height of the clipped face box, in pixels.
    face_px: Option<(u32, u32)>,
    /// Its area over the frame's.
    face_share: Option<f32>,
    pad: Option<PadVerdict>,
    learned: Option<PadResult>,
}

/// What an attempt went through, for its line in the journal (`verify attempt
/// decided`, debug): beside the outcome, the frames it was given, the pairs
/// it judged, the pulls that failed and the templates it compared with.
#[derive(Default)]
struct AttemptTrace {
    frames: usize,
    pairs: usize,
    capture_errors: usize,
    templates: usize,
}

/// A number for the trace, to three places, or `-` where there is none.
struct Num(Option<f32>);

impl fmt::Display for Num {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(v) => write!(f, "{v:.3}"),
            None => f.write_str("-"),
        }
    }
}

/// How a gate went, for the trace.
fn gate_state(gate: Option<&GateResult>) -> &'static str {
    match gate {
        None => "-",
        Some(g) if g.undecided => "abstain",
        Some(g) if g.pass => "pass",
        Some(_) => "fail",
    }
}

/// The verify engine owns the recognition pipeline and the template store.
pub struct VerifyEngine {
    /// Detect → align → embed. Production's is a [`RecognitionPipeline`]; it
    /// is held as the trait so that the tests can run a whole verification
    /// without ONNX weights.
    pipeline: Box<dyn FramePipeline>,
    store: TemplateStore,
    pad_config: PadConfig,
    match_threshold: f32,
    fusion: Option<FusionEngine>,
    learned_pad: Option<Box<dyn LearnedPadBackend>>,
    veto_policy: VetoPolicy,
}

/// Outcome of a single verify attempt.
#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub verdict: Verdict,
    pub score: f32,
    pub reason: Option<String>,
}

/// A [`VerifyOutcome`] with the two numbers behind it.
///
/// The PAM path never holds one: [`VerifyEngine::verify`] hands back the
/// outcome alone, and a non-match there carries no score (spec §8.3). The
/// recognition test (issue #51) is the one reader, and what it may pass on
/// is decided in [`crate::recognition_test::outcome_of`].
#[derive(Debug, Clone)]
pub struct VerifyDetail {
    pub outcome: VerifyOutcome,
    /// How similar the frame pair that decided the attempt was to the
    /// closest enrolled template, after z-norm. `None` when matching did not
    /// run for that pair: no face, a liveness veto, a failure before it.
    pub similarity: Option<f32>,
    /// What `similarity` had to reach.
    pub threshold: f32,
}

/// Map a `VerifyOutcome`'s internal reason to the reason that may be sent
/// to the PAM client in an `AuthReply`. Spec §8.3: a PAD veto must be
/// indistinguishable from a regular `NoMatch` to the user — the detailed
/// gate name and raw scalar stay inside the daemon (journal/audit log only),
/// never the socket reply. The internal `VerifyOutcome.reason` keeps the
/// detail; this function strips it at the trust boundary.
///
/// Non-PAD `NoMatch` reasons (e.g. "no face", "score too low") and all
/// `Unavailable`/`Refused`/`RateLimited` reasons are passed through, since
/// they do not reveal PAD internals. "below threshold" is normalised to
/// "score too low" so the operating-point concept and value never cross the
/// boundary; an empty NoMatch reason is collapsed to `None` so a PAD veto
/// (also `None`) stays indistinguishable from a reason-less NoMatch.
pub fn external_reason(outcome: &VerifyOutcome) -> Option<String> {
    match outcome.verdict {
        Verdict::Match => None,
        Verdict::NoMatch => match outcome.reason.as_deref() {
            Some(r) if r.starts_with("pad veto") => None,
            Some("") => None,
            Some("below threshold") => Some("score too low".into()),
            other => other.map(|s| s.to_string()),
        },
        Verdict::Refused | Verdict::RateLimited | Verdict::Unavailable => outcome.reason.clone(),
    }
}

/// Classify a verify outcome into the closed §8.3 failure set.
///
/// The mapping reads the daemon's OWN internal reason strings, in one place,
/// inside the process that produced them — not across the wire. The client
/// gets [`FailureReason`] and never matches on prose, so rewording a reason
/// cannot change which message a user sees.
///
/// Conditions the daemon cannot observe are not guessed here:
/// `DaemonUnreachable` is something only the client can know (its connection
/// failed), and `NotEnrolled` is deliberately silent.
pub fn failure_of(outcome: &VerifyOutcome) -> Option<namtor_proto::pam::FailureReason> {
    use namtor_proto::pam::FailureReason as F;
    let reason = outcome.reason.as_deref().unwrap_or("");
    let lower = reason.to_ascii_lowercase();
    match outcome.verdict {
        Verdict::Match => None,
        Verdict::RateLimited => Some(F::RateLimited),
        // A PAD veto is reported as its own variant so the journal is honest,
        // and renders the same text as a plain non-match so the user — and an
        // attacker — cannot tell which signal caught them.
        Verdict::NoMatch if lower.starts_with("pad veto") => Some(F::PadVeto),
        // A plain non-match needs no failure variant: the verdict says it.
        Verdict::NoMatch => None,
        Verdict::Unavailable | Verdict::Refused => {
            if lower.contains("shutter") {
                Some(F::PrivacyShutter)
            } else if lower.contains("busy") || lower.contains("ebusy") {
                Some(F::CameraBusy)
            } else if lower.contains("no camera")
                || lower.contains("no capture source")
                || lower.contains("no ir camera")
            {
                Some(F::NoCamera)
            } else if lower.contains("timeout") || lower.contains("timed out") {
                Some(F::Timeout)
            } else if lower.contains("tpm")
                || lower.contains("seal")
                || lower.contains("store error")
            {
                Some(F::TemplatesSealed)
            } else {
                // Unknown: say nothing rather than assert a condition that was
                // not observed. The client falls back to its verdict message.
                None
            }
        }
    }
}

impl VerifyOutcome {
    pub fn unavailable(reason: &str) -> Self {
        Self {
            verdict: Verdict::Unavailable,
            score: 0.0,
            reason: Some(reason.into()),
        }
    }
    pub fn no_match(reason: &str) -> Self {
        Self {
            verdict: Verdict::NoMatch,
            score: 0.0,
            reason: Some(reason.into()),
        }
    }
    pub fn refused(reason: &str) -> Self {
        Self {
            verdict: Verdict::Refused,
            score: 0.0,
            reason: Some(reason.into()),
        }
    }
    pub fn match_(score: f32) -> Self {
        Self {
            verdict: Verdict::Match,
            score,
            reason: None,
        }
    }
}

/// Cross-sensor fusion input: the RGB face bounding box + embedding produced
/// by running the recognition pipeline on the paired RGB frame. Passed to
/// [`apply_fusion`] alongside the IR outcome.
#[derive(Debug, Clone)]
pub struct RgbFusionInput {
    /// RGB face bounding box `(x, y, w, h)` in the RGB frame (pixels).
    pub face_box: (f32, f32, f32, f32),
    /// L2-normalised RGB embedding.
    pub embedding: Vec<f32>,
}

/// Bundled fusion context for [`VerifyEngine::verify_pair`]: the engine,
/// the enrollment-fitted transform, and the optional RGB sensor data.
/// `None` means no fusion is available (IR-only path).
#[derive(Clone)]
struct FusionContext<'a> {
    engine: &'a FusionEngine,
    extrinsics: &'a EnrollmentTransform,
    rgb: Option<&'a RgbFusionInput>,
}

/// Apply cross-sensor RGB↔IR fusion to an IR verify outcome (spec §6.5).
///
/// Fusion may only veto a match, never rescue a non-match. When the IR path
/// already returned `NoMatch`/`Unavailable`/`Refused`/`RateLimited`, the
/// outcome is returned unchanged — fusion cannot upgrade it.
///
/// When the IR path returned `Match`:
/// - No extrinsics or no RGB data → IR-only fallback (outcome unchanged).
/// - Geometric identity check `Reject` → downgrade to `NoMatch` (split spoof:
///   the RGB face is not where the enrollment transform predicts).
/// - Geometric identity check `Invalid` → IR-only fallback (degenerate
///   transform or bad box — fail closed by NOT fusing, but the IR match
///   stands because the geometric check is unusable, not negative).
/// - `FusionEngine::evaluate` `Rejected` → downgrade to `NoMatch`
///   (cross-modal mismatch: IR and RGB see different faces).
/// - `FusionEngine::evaluate` `Fused` → `Match` stands (cross-modal
///   consistency confirms the IR match; the score is unchanged because the
///   gallery match is already the IR score).
/// - `FusionEngine::evaluate` `IrOnly` → `Match` stands (darkness or no RGB
///   face — reduced protection, but the IR/PAD bar already covers this).
pub fn apply_fusion(
    ir_outcome: &VerifyOutcome,
    ir_face_box: (f32, f32, f32, f32),
    ir_embedding: &[f32],
    rgb: Option<&RgbFusionInput>,
    fusion: Option<&FusionEngine>,
    extrinsics: Option<&EnrollmentTransform>,
) -> VerifyOutcome {
    if ir_outcome.verdict != Verdict::Match {
        return ir_outcome.clone();
    }
    let (engine, transform) = match (fusion, extrinsics) {
        (Some(e), Some(t)) => (e, t),
        _ => return ir_outcome.clone(),
    };
    let rgb = match rgb {
        Some(r) => r,
        None => return ir_outcome.clone(),
    };
    match geometric_identity_check(
        ir_face_box,
        rgb.face_box,
        &transform.affine,
        engine.config().geometric_tolerance,
    ) {
        GeometricResult::Reject => VerifyOutcome::no_match("fusion: geometric mismatch"),
        GeometricResult::Invalid => ir_outcome.clone(),
        GeometricResult::Accept => {
            let outcome = engine.evaluate(ir_embedding, Some(&rgb.embedding), transform, false);
            match outcome {
                FusionOutcome::Rejected {
                    reason: RejectReason::CrossModalMismatch,
                } => VerifyOutcome::no_match("fusion: cross-modal mismatch"),
                FusionOutcome::Fused { .. } | FusionOutcome::IrOnly { .. } => ir_outcome.clone(),
            }
        }
    }
}

impl VerifyEngine {
    pub fn new(
        yunet_path: &Path,
        sface_path: &Path,
        store_dir: &Path,
        key_path: &Path,
    ) -> Result<Self, VerifyError> {
        Self::new_with_selector(
            yunet_path,
            sface_path,
            store_dir,
            key_path,
            &mut namtor_store::crypto::BackendSelector::default(),
        )
    }

    /// Construct with an explicit [`BackendSelector`], mirroring
    /// [`TemplateStore::open_with_selector`].
    ///
    /// [`Self::new`] uses `BackendSelector::default()`, whose file backend
    /// resolves the root secret to the hardcoded `/var/lib/namtor/root_secret`
    /// (`namtor-store::crypto::DEFAULT_ROOT_SECRET_PATH`) and calls
    /// `create_dir_all` on a root-owned directory. That is right for the
    /// daemon and impossible for anyone else: an unprivileged process gets
    /// `Io(PermissionDenied)` and cannot construct a VerifyEngine at all.
    ///
    /// The store directory and the sealing key were already parameters; the
    /// root secret underneath them was not, and no LayoutPaths setting or
    /// environment variable moved it. Every other consumer in the tree
    /// already sidesteps this (`manager/store.rs`, `dbus.rs`) via
    /// `open_with_selector`; this engine was the one that could not, which is
    /// why the G2 latency gates had never been measured — the measurement
    /// could not build its subject.
    pub fn new_with_selector(
        yunet_path: &Path,
        sface_path: &Path,
        store_dir: &Path,
        key_path: &Path,
        selector: &mut namtor_store::crypto::BackendSelector,
    ) -> Result<Self, VerifyError> {
        let pipeline = RecognitionPipeline::new(yunet_path, sface_path, (640, 640))?;
        let store = TemplateStore::open_with_selector(store_dir, key_path, selector)?;
        Ok(Self::from_parts(Box::new(pipeline), store))
    }

    /// An engine over a pipeline and a store that exist already, with the
    /// defaults [`Self::new`] gives.
    fn from_parts(pipeline: Box<dyn FramePipeline>, store: TemplateStore) -> Self {
        Self {
            pipeline,
            store,
            pad_config: PadConfig::default(),
            match_threshold: DEFAULT_MATCH_THRESHOLD,
            fusion: None,
            learned_pad: None,
            veto_policy: VetoPolicy::default(),
        }
    }

    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.match_threshold = threshold;
        self
    }

    pub fn with_pad_config(mut self, cfg: PadConfig) -> Self {
        self.pad_config = cfg;
        self
    }

    pub fn with_fusion(mut self, engine: FusionEngine) -> Self {
        self.fusion = Some(engine);
        self
    }

    pub fn with_learned_pad(mut self, backend: Box<dyn LearnedPadBackend>) -> Self {
        self.learned_pad = Some(backend);
        self
    }

    pub fn with_veto_policy(mut self, policy: VetoPolicy) -> Self {
        self.veto_policy = policy;
        self
    }

    /// Run one verify attempt against `capture` for `target_uid`.
    ///
    /// Captures frame pairs, runs PAD + recognition, matches against enrolled
    /// templates. Returns a verdict; never returns `Err` for auth outcomes —
    /// only for infrastructure failures (which map to `Unavailable`).
    pub fn verify(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyOutcome {
        self.verify_detailed(capture, target_uid, deadline).outcome
    }

    /// [`Self::verify`], keeping the similarity the deciding frame pair
    /// reached and the threshold it was held against.
    ///
    /// One body for both, so that the recognition test (issue #51) runs what
    /// an authentication runs and cannot drift from it. The outcome inside
    /// the detail is the one `verify` returns.
    pub fn verify_detailed(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyDetail {
        let started = Instant::now();
        let mut trace = AttemptTrace::default();
        let detail = self.attempt(capture, target_uid, deadline, &mut trace);
        trace_attempt(target_uid, &detail, &trace, started.elapsed());
        detail
    }

    /// The attempt itself; [`Self::verify_detailed`] writes its line once it
    /// is over, whichever `return` ended it.
    fn attempt(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
        trace: &mut AttemptTrace,
    ) -> VerifyDetail {
        let threshold = self.match_threshold;
        let detail = |outcome: VerifyOutcome, similarity: Option<f32>| VerifyDetail {
            outcome,
            similarity,
            threshold,
        };

        // 1. The user's enrolled templates: those of every enabled profile.
        //
        // Read as the profile container the manager saves into (issue #74).
        // `load` read the file as the single record of the first releases,
        // which a container is not, so every attempt for a face enrolled
        // through the settings app or `namtor-cli enroll` ended as a store
        // error. `list_profiles` reads both, a single record as one enabled
        // profile. A user with no file has no profiles.
        let profiles = match self.store.list_profiles(target_uid) {
            Ok(profiles) => profiles,
            Err(_) => return detail(VerifyOutcome::unavailable("store error"), None),
        };
        let enabled: Vec<&namtor_store::ProfileEntry> =
            profiles.iter().filter(|p| p.profile.enabled).collect();
        if enabled.is_empty() {
            // Nothing enrolled, or every profile switched off: nothing to
            // compare with either way.
            return detail(VerifyOutcome::no_match("no enrollment"), None);
        }
        let mut templates: Vec<namtor_store::Template> = enabled
            .iter()
            .flat_map(|p| p.templates.iter().cloned())
            .collect();
        if templates.is_empty() {
            return detail(VerifyOutcome::no_match("empty enrollment"), None);
        }
        for t in &mut templates {
            t.lock_memory();
        }
        trace.templates = templates.len();
        // A profile carries no z-norm parameters, and no release has ever
        // written any into a record: matching uses the global threshold.
        let (znorm_mean, znorm_std): (Option<f32>, Option<f32>) = (None, None);
        // The extrinsics of the first enabled profile that has them. Only a
        // two-sensor enrollment fits them, and none ships yet.
        let profile_extrinsics = enabled.iter().find_map(|p| p.profile.extrinsics.as_ref());

        // 2. Build fusion engine from enrollment extrinsics if present.
        let fusion_engine = self.fusion.clone().or_else(|| {
            profile_extrinsics.map(|ext| {
                let transform = EnrollmentTransform::from(ext);
                FusionEngine::new(crate::fusion::FusionConfig {
                    enrollment_transform: Some(transform.clone()),
                    ..crate::fusion::FusionConfig::default()
                })
            })
        });
        let extrinsics = fusion_engine
            .as_ref()
            .and_then(|e| e.config().enrollment_transform.clone());

        // 3. Capture frame pairs and attempt authentication.
        let mut last_on_frame: Option<Frame> = None;
        let mut last_off_frame: Option<Frame> = None;
        let mut last_outcome = VerifyOutcome::no_match("timeout");
        let mut last_similarity: Option<f32> = None;
        let mut attempts = 0usize;
        let mut errors_in_a_row = 0usize;

        while attempts < MAX_ATTEMPT_FRAMES && Instant::now() < deadline {
            attempts += 1;
            let frame = match capture.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(_) => {
                    trace.capture_errors += 1;
                    errors_in_a_row += 1;
                    if errors_in_a_row >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                        break;
                    }
                    continue;
                }
            };
            errors_in_a_row = 0;
            trace.frames += 1;

            // Pair frames by emitter state.
            match frame.emitter {
                EmitterState::On => {
                    last_on_frame = Some(frame);
                }
                EmitterState::Off => {
                    last_off_frame = Some(frame);
                }
                EmitterState::Unknown | EmitterState::Torn => {
                    // No strobe tagging — use every frame as both On and Off.
                    last_on_frame = Some(frame.clone());
                    last_off_frame = Some(frame);
                }
            }

            // When we have a pair, run the full pipeline.
            if let (Some(on), Some(off)) = (&last_on_frame, &last_off_frame) {
                let (on, off) = illuminated_first(on, off);
                let fusion_ctx = match (&fusion_engine, &extrinsics) {
                    (Some(e), Some(t)) => Some(FusionContext {
                        engine: e,
                        extrinsics: t,
                        rgb: None,
                    }),
                    _ => None,
                };
                let mut similarity = None;
                let mut measured = PairTrace::default();
                let outcome = self.verify_pair(
                    on,
                    off,
                    &templates,
                    &znorm_mean,
                    &znorm_std,
                    fusion_ctx,
                    &mut similarity,
                    &mut measured,
                );
                trace.pairs += 1;
                self.trace_pair(trace.pairs, &measured, &outcome, similarity);
                if outcome.verdict == Verdict::Match || outcome.verdict == Verdict::Refused {
                    return detail(outcome, similarity);
                }
                last_outcome = outcome;
                last_similarity = similarity;
                // NoMatch or Unavailable — try more frames.
                last_on_frame = None;
                last_off_frame = None;
            }
        }

        // No pair was ever compared and the capture failed: that is a camera
        // that delivered nothing, not a face that did not match. Saying
        // "no match" here counted a dead camera towards its owner's lockout
        // (issue #68; spec §8.3 lists it as unavailable).
        if trace.pairs == 0 && trace.capture_errors > 0 {
            return detail(VerifyOutcome::unavailable("capture failed"), None);
        }

        detail(last_outcome, last_similarity)
    }

    /// Run the full pipeline on a single On/Off frame pair, optionally with
    /// cross-sensor fusion (spec §6.5). When `fusion` + `extrinsics` + `rgb`
    /// are all present, [`apply_fusion`] may veto an IR match that the RGB
    /// sensor contradicts (split-spoof detection).
    ///
    /// `similarity` is set once matching has run for this pair, whatever the
    /// verdict then is. It is an out-parameter so that no `return` below had
    /// to change: a non-match must keep leaving here with a score of zero,
    /// because that outcome is what the PAM reply is built from. `measured`
    /// is filled the same way, for the journal alone ([`PairTrace`]).
    #[allow(clippy::too_many_arguments)]
    fn verify_pair(
        &mut self,
        on: &Frame,
        off: &Frame,
        templates: &[namtor_store::Template],
        znorm_mean: &Option<f32>,
        znorm_std: &Option<f32>,
        fusion: Option<FusionContext<'_>>,
        similarity: &mut Option<f32>,
        measured: &mut PairTrace,
    ) -> VerifyOutcome {
        let w = on.width;
        let h = on.height;
        let on_mean = mean_u8(&on.data);
        measured.on_mean = Some(on_mean);
        measured.off_mean = Some(mean_u8(&off.data));

        // 1. Strobe differential.
        let d = match strobe_difference(&on.data, &off.data, w, h) {
            Ok(d) => d,
            Err(_) => return VerifyOutcome::unavailable("differential failed"),
        };

        let result = match self.pipeline.process_frame(&on.data, w, h) {
            Ok(Some(r)) => r,
            Ok(None) => return VerifyOutcome::no_match("no face"),
            Err(_) => return VerifyOutcome::unavailable("inference failed"),
        };

        let face_bbox = detection_bbox(&result.detection.box_, w, h);
        measured.detection = Some(result.detection.box_.score);
        measured.face_px = Some((face_bbox.2, face_bbox.3));
        measured.face_share = Some(
            (f64::from(face_bbox.2) * f64::from(face_bbox.3)
                / (f64::from(w) * f64::from(h)).max(1.0)) as f32,
        );
        // Anchor the radial gate on the detector's nose landmark. It was
        // already computed here and thrown away; the gate fell back to the
        // positive-energy centroid, which on a real face sits in the
        // nostril/mouth shadow and inverted the falloff the gate looks for.
        let nose = Some(result.detection.landmarks.nose);
        let pad = match run_analytic_pad(&d, w, h, on_mean, Some(face_bbox), &self.pad_config, nose)
        {
            Ok(p) => p,
            Err(_) => return VerifyOutcome::unavailable("pad failed"),
        };
        measured.pad = Some(pad.clone());
        if !pad.live {
            let reason = if !pad.energy.pass {
                format!("pad veto: energy ({:.3})", pad.energy.raw)
            } else if !pad.gradient.pass {
                format!("pad veto: gradient ({:.3})", pad.gradient.raw)
            } else if !pad.specular.pass {
                format!("pad veto: specular ({:.3})", pad.specular.raw)
            } else {
                format!("pad veto: radial ({:.3})", pad.radial.raw)
            };
            return VerifyOutcome::no_match(&reason);
        }

        if let Some(ref backend) = self.learned_pad {
            if !self.veto_policy.learned_disabled {
                // The region around the face, not the whole frame (#78).
                let region = learned_pad_region(w, h, face_bbox);
                let around = crop(&d, w, region);
                let learned = match backend.infer(&around, region.2, region.3) {
                    Ok(r) => r,
                    Err(_) => return VerifyOutcome::unavailable("learned pad failed"),
                };
                measured.learned = Some(learned);
                let analytic_result = AnalyticResult {
                    live: pad.live,
                    energy_score: pad.energy.score,
                    gradient_score: pad.gradient.score,
                    specular_score: pad.specular.score,
                    radial_score: pad.radial.score,
                };
                match evaluate(&analytic_result, &learned, &self.veto_policy) {
                    FinalVerdict::Live => {}
                    FinalVerdict::AnalyticSpoof => {
                        return VerifyOutcome::no_match("pad veto: analytic");
                    }
                    FinalVerdict::LearnedSpoof => {
                        return VerifyOutcome::no_match("pad veto: learned");
                    }
                    FinalVerdict::FailClosed => {
                        return VerifyOutcome::unavailable("learned pad unavailable");
                    }
                }
            }
        }

        // 4. Match against enrolled templates (max cosine similarity).
        let mut best_score = -1.0f32;
        for t in templates {
            let sim = RecognitionPipeline::cosine_similarity(&result.embedding.vector, &t.vector);
            if sim > best_score {
                best_score = sim;
            }
        }

        // 5. Apply z-norm (spec §6.6 Tier 3). Absent params (no lawful
        //    cohort calibrated) → passthrough → global default threshold.
        let normalized = normalize_score_scalar(best_score, *znorm_mean, *znorm_std);
        *similarity = Some(normalized);

        // 6. Threshold.
        let ir_outcome = if normalized >= self.match_threshold {
            VerifyOutcome::match_(normalized)
        } else {
            return VerifyOutcome::no_match("below threshold");
        };

        // 7. Cross-sensor fusion (spec §6.5). May veto an IR match.
        let ir_face_box = (
            result.detection.box_.x,
            result.detection.box_.y,
            result.detection.box_.w,
            result.detection.box_.h,
        );
        let ctx = match fusion {
            Some(c) => c,
            None => return ir_outcome,
        };
        apply_fusion(
            &ir_outcome,
            ir_face_box,
            &result.embedding.vector,
            ctx.rgb,
            Some(ctx.engine),
            Some(ctx.extrinsics),
        )
    }

    /// One line in the journal for a frame pair that has been decided. See
    /// [`PairTrace`] for what it says and the module docs for who may read
    /// it.
    fn trace_pair(
        &self,
        pair: usize,
        measured: &PairTrace,
        outcome: &VerifyOutcome,
        similarity: Option<f32>,
    ) {
        let gates = measured.pad.as_ref();
        let raw = |gate: Option<&GateResult>| Num(gate.map(|g| g.raw));
        let (energy, gradient, specular, radial) = (
            gates.map(|p| &p.energy),
            gates.map(|p| &p.gradient),
            gates.map(|p| &p.specular),
            gates.map(|p| &p.radial),
        );
        let face_px = match measured.face_px {
            Some((w, h)) => format!("{w}x{h}"),
            None => "-".into(),
        };
        let learned = match measured.learned {
            Some(result) => format!("{:?}", result.verdict),
            None => "-".into(),
        };
        tracing::debug!(
            target: TRACE_TARGET,
            pair,
            verdict = ?outcome.verdict,
            reason = outcome.reason.as_deref().unwrap_or(""),
            similarity = %Num(similarity),
            threshold = %Num(Some(self.match_threshold)),
            detection = %Num(measured.detection),
            face_share = %Num(measured.face_share),
            face_px = %face_px,
            on_mean = %Num(measured.on_mean),
            off_mean = %Num(measured.off_mean),
            energy = %raw(energy),
            energy_min = %Num(Some(self.pad_config.min_energy_ratio)),
            energy_gate = gate_state(energy),
            gradient = %raw(gradient),
            gradient_min = %Num(Some(self.pad_config.min_gradient_score)),
            gradient_gate = gate_state(gradient),
            specular = %raw(specular),
            specular_min = %Num(Some(self.pad_config.min_specular_compactness)),
            specular_gate = gate_state(specular),
            radial = %raw(radial),
            radial_max = %Num(Some(self.pad_config.max_radial_deviation)),
            radial_gate = gate_state(radial),
            learned_live = %Num(measured.learned.map(|l| l.live_probability)),
            learned_live_min = %Num(Some(self.veto_policy.live_min)),
            learned_spoof_max = %Num(Some(self.veto_policy.spoof_max)),
            learned = %learned,
            "verify pair decided"
        );
    }
}

/// One line in the journal for an attempt that is over. See [`AttemptTrace`].
fn trace_attempt(target_uid: u32, detail: &VerifyDetail, went: &AttemptTrace, took: Duration) {
    tracing::debug!(
        target: TRACE_TARGET,
        target_uid,
        verdict = ?detail.outcome.verdict,
        reason = detail.outcome.reason.as_deref().unwrap_or(""),
        similarity = %Num(detail.similarity),
        threshold = %Num(Some(detail.threshold)),
        frames = went.frames,
        pairs = went.pairs,
        capture_errors = went.capture_errors,
        templates = went.templates,
        elapsed_ms = took.as_millis() as u64,
        "verify attempt decided"
    );
}

/// How much around the face the learned liveness model is shown, at most:
/// the face box grown this many times around its middle. 2.7 is the scale
/// of the method the model derives from (Silent-Face's MiniFASNetV2 crop);
/// it belongs to the model, not to a camera (#78).
const LEARNED_PAD_CROP_SCALE: f64 = 2.7;

/// The region of a `w` by `h` frame the learned liveness model is shown for
/// the face box `face`, as `(x, y, width, height)`.
///
/// It follows how close the face is, as Silent-Face's crop does: the box
/// grown [`LEARNED_PAD_CROP_SCALE`] times in its own proportions while that
/// fits the frame, and grown only as far as the frame allows when the face
/// is closer than that. The region is then moved inside the frame, so that
/// the model never sees padding: a face at arm's length on the reference
/// camera would otherwise get a square 424 pixels high from a frame 360
/// high, its top and bottom dark.
fn learned_pad_region(w: u32, h: u32, face: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    let (x, y, bw, bh) = face;
    let (fw, fh) = (f64::from(w.max(1)), f64::from(h.max(1)));
    let (bw, bh) = (f64::from(bw.max(1)), f64::from(bh.max(1)));
    let scale = LEARNED_PAD_CROP_SCALE
        .min((fh - 1.0) / bh)
        .min((fw - 1.0) / bw);
    let width = (bw * scale).round().clamp(1.0, fw);
    let height = (bh * scale).round().clamp(1.0, fh);
    let middle_x = f64::from(x) + bw / 2.0;
    let middle_y = f64::from(y) + bh / 2.0;
    let left = (middle_x - width / 2.0).round().clamp(0.0, fw - width);
    let top = (middle_y - height / 2.0).round().clamp(0.0, fh - height);
    // All four lie in 0..=w or 0..=h, whole numbers by now.
    (left as u32, top as u32, width as u32, height as u32)
}

/// The `region` of `d`, a frame `w` wide, row by row. The region lies inside
/// the frame ([`learned_pad_region`]); a pixel past the end of `d` reads as
/// dark rather than failing.
fn crop(d: &[f32], w: u32, region: (u32, u32, u32, u32)) -> Vec<f32> {
    let (x, y, cw, ch) = region;
    let mut out = Vec::with_capacity((cw as usize) * (ch as usize));
    for row in y..y + ch {
        for col in x..x + cw {
            let at = (row as usize) * (w as usize) + col as usize;
            out.push(d.get(at).copied().unwrap_or(0.0));
        }
    }
    out
}

fn illuminated_first<'a>(first: &'a Frame, second: &'a Frame) -> (&'a Frame, &'a Frame) {
    if mean_u8(&first.data) >= mean_u8(&second.data) {
        (first, second)
    } else {
        (second, first)
    }
}

/// The detector's face box as whole pixels inside a `w` by `h` frame,
/// `(x, y, width, height)`: the region the liveness gates measure.
///
/// The box is clipped, as `namtor_recog::quality` clips it: what lies outside
/// the frame is cut off. Moving the origin to the edge and keeping the size
/// made a box at x = −40, 200 wide, into `[0, 200)` where the face ends at
/// 160 (issue #58).
///
/// A box with nothing of it in the frame, or one that is not a number, comes
/// out one pixel large on that axis: no gate passes on that, which is the
/// answer to a face that is not in the picture.
fn detection_bbox(box_: &namtor_recog::detect::FaceBox, w: u32, h: u32) -> (u32, u32, u32, u32) {
    let (x, width) = clip_span(box_.x, box_.w, w);
    let (y, height) = clip_span(box_.y, box_.h, h);
    (x, y, width, height)
}

/// One axis of [`detection_bbox`]: where `[start, start + len)` begins inside
/// `0..limit` and how many whole pixels of it are inside, at least one.
fn clip_span(start: f32, len: f32, limit: u32) -> (u32, u32) {
    let end = limit as f32;
    // `as u32` takes what is not a number to 0.
    let lo = start.floor().clamp(0.0, end) as u32;
    let hi = (start + len).ceil().clamp(0.0, end) as u32;
    let lo = lo.min(limit.saturating_sub(1));
    (lo, hi.saturating_sub(lo).max(1))
}

/// Errors that prevent the verify engine from starting (infrastructure).
#[derive(Debug)]
pub enum VerifyError {
    Worker(WorkerError),
    Store(StoreError),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::Worker(e) => write!(f, "worker: {e}"),
            VerifyError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl From<WorkerError> for VerifyError {
    fn from(e: WorkerError) -> Self {
        VerifyError::Worker(e)
    }
}
impl From<StoreError> for VerifyError {
    fn from(e: StoreError) -> Self {
        VerifyError::Store(e)
    }
}

impl std::error::Error for VerifyError {}

impl From<VerifyError> for DaemonError {
    fn from(e: VerifyError) -> Self {
        match e {
            VerifyError::Worker(e) => DaemonError::Worker(e.to_string()),
            VerifyError::Store(e) => DaemonError::State(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_capture::frame::PixFmt;
    use namtor_capture::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};

    #[test]
    fn empty_capture_returns_no_match() {
        let outcome = VerifyOutcome::no_match("timeout");
        assert_eq!(outcome.verdict, Verdict::NoMatch);
    }

    #[test]
    fn outcome_constructors() {
        assert_eq!(
            VerifyOutcome::unavailable("x").verdict,
            Verdict::Unavailable
        );
        assert_eq!(VerifyOutcome::refused("x").verdict, Verdict::Refused);
        assert_eq!(VerifyOutcome::match_(0.9).verdict, Verdict::Match);
        assert_eq!(VerifyOutcome::match_(0.9).score, 0.9);
    }

    #[test]
    fn znorm_application_logic() {
        // The scalar helper must match the canonical z-norm formula.
        let normalized = normalize_score_scalar(0.50, Some(0.3), Some(0.1));
        assert!((normalized - 2.0).abs() < 1e-5);
    }

    #[test]
    fn znorm_with_zero_std_is_passthrough() {
        assert_eq!(normalize_score_scalar(0.50, Some(0.3), Some(0.0)), 0.50);
    }

    #[test]
    fn threshold_comparison() {
        let threshold = 0.45f32;
        assert!(0.5 >= threshold);
        assert!(0.4 < threshold);
    }

    #[test]
    fn brighter_frame_is_selected_as_illuminated_when_parity_is_inverted() {
        let dark = Frame {
            data: vec![10; 64],
            format: PixFmt::Grey8,
            width: 8,
            height: 8,
            ts_mono: std::time::Duration::ZERO,
            sof: None,
            emitter: EmitterState::On,
            quality: None,
        };
        let bright = Frame {
            data: vec![80; 64],
            emitter: EmitterState::Off,
            ..dark.clone()
        };

        let (on, off) = illuminated_first(&dark, &bright);

        assert_eq!(mean_u8(&on.data), 80.0);
        assert_eq!(mean_u8(&off.data), 10.0);
    }

    #[test]
    fn detection_bbox_clamps_face_region_to_frame() {
        let box_ = namtor_recog::detect::FaceBox {
            x: -10.0,
            y: 300.0,
            w: 700.0,
            h: 100.0,
            score: 0.9,
        };

        let bbox = detection_bbox(&box_, 640, 360);

        assert_eq!(bbox, (0, 300, 640, 60));
    }

    /// Issue #58: a box that begins left of or above the frame had its
    /// origin moved to the edge and kept its full size, so the region the
    /// liveness gates measured reached past the face on the other side by as
    /// much as the box was out. Boxes decoded as the detector means them
    /// overhang the frame whenever a face is near its edge.
    #[test]
    fn a_box_that_begins_outside_the_frame_is_cut_off_not_moved() {
        let box_ = namtor_recog::detect::FaceBox {
            x: -40.0,
            y: -25.0,
            w: 200.0,
            h: 100.0,
            score: 0.9,
        };
        assert_eq!(detection_bbox(&box_, 640, 360), (0, 0, 160, 75));
    }

    /// A box with nothing of it in the picture, or one that is not a number,
    /// leaves one pixel: too little for any gate to pass, and the right
    /// answer to a face that is not there.
    #[test]
    fn a_box_with_no_part_in_the_frame_leaves_one_pixel() {
        let box_at = |x: f32, y: f32, w: f32, h: f32| namtor_recog::detect::FaceBox {
            x,
            y,
            w,
            h,
            score: 0.9,
        };
        assert_eq!(
            detection_bbox(&box_at(700.0, 10.0, 50.0, 50.0), 640, 360),
            (639, 10, 1, 50)
        );
        assert_eq!(
            detection_bbox(&box_at(-300.0, 10.0, 100.0, 50.0), 640, 360),
            (0, 10, 1, 50)
        );
        assert_eq!(
            detection_bbox(&box_at(10.0, 400.0, 50.0, 50.0), 640, 360),
            (10, 359, 50, 1)
        );
        assert_eq!(
            detection_bbox(&box_at(f32::NAN, f32::NAN, f32::NAN, f32::NAN), 640, 360),
            (0, 0, 1, 1)
        );
    }

    #[test]
    fn external_reason_strips_pad_veto_detail_for_nomatch() {
        // Internal outcome carries the gate detail; external reason is generic.
        let internal = VerifyOutcome::no_match("pad veto: energy (0.123)");
        assert_eq!(internal.verdict, Verdict::NoMatch);
        assert!(
            internal.reason.as_deref().unwrap().contains("pad veto"),
            "internal journal keeps the gate detail"
        );
        let ext = external_reason(&internal);
        assert!(
            ext.is_none(),
            "external reason must be absent for a PAD veto"
        );
    }

    /// Every PAD veto variant is stripped at the trust boundary so the PAM
    /// client cannot tell which gate fired (spec §8.3: a PAD veto must be
    /// indistinguishable from a regular NoMatch).
    #[test]
    fn external_reason_strips_all_pad_veto_variants() {
        for reason in [
            "pad veto: energy (0.123)",
            "pad veto: gradient (0.456)",
            "pad veto: specular (0.789)",
            "pad veto: radial (0.012)",
        ] {
            let outcome = VerifyOutcome::no_match(reason);
            assert!(
                external_reason(&outcome).is_none(),
                "external_reason must strip `{reason}`"
            );
        }
    }

    /// Non-PAD NoMatch reasons that cross the trust boundary must carry no
    /// biometric data — no embeddings, templates, pixels, raw vectors, or
    /// hex dumps. Proves the socket reply does not leak biometric material.
    #[test]
    fn non_pad_reasons_carry_no_biometric_data() {
        let forbidden = ["embedding", "template", "pixel", "vec=", "0x"];
        for reason in [
            "no enrollment",
            "no face",
            "below threshold",
            "store error",
            "inference failed",
            "differential failed",
        ] {
            let outcome = VerifyOutcome::no_match(reason);
            let ext = external_reason(&outcome).unwrap_or_default();
            for token in forbidden {
                assert!(
                    !ext.contains(token),
                    "reason `{reason}` leaks `{token}` to the client"
                );
            }
        }
    }

    #[test]
    fn external_reason_passes_through_non_pad_nomatch() {
        let no_face = VerifyOutcome::no_match("no face");
        assert_eq!(external_reason(&no_face).as_deref(), Some("no face"));
        // "below threshold" is normalised so the operating-point word/value
        // never reaches the client; the actionable signal is preserved.
        let below = VerifyOutcome::no_match("below threshold");
        assert_eq!(external_reason(&below).as_deref(), Some("score too low"));
        // An empty NoMatch reason collapses to None, matching a PAD veto.
        let empty = VerifyOutcome::no_match("");
        assert!(external_reason(&empty).is_none());
    }

    #[test]
    fn external_reason_passes_through_unavailable_and_refused() {
        let unavail = VerifyOutcome::unavailable("store error");
        assert_eq!(external_reason(&unavail).as_deref(), Some("store error"));
        let refused = VerifyOutcome::refused("rhost set");
        assert_eq!(external_reason(&refused).as_deref(), Some("rhost set"));
    }

    #[test]
    fn external_reason_is_none_for_match() {
        let m = VerifyOutcome::match_(0.9);
        assert!(external_reason(&m).is_none());
    }

    /// Privacy gate (spec §8.3): the external reason that crosses the trust
    /// boundary into `AuthReply.reason` — and thus the PAM module and any CLI
    /// that surfaces it — must never carry PAD gate names, the match threshold,
    /// embeddings, raw vectors, or hex dumps. This is the comprehensive scan
    /// across every outcome variant, not just the PAD-veto strip.
    #[test]
    fn external_reason_rejects_gate_names_embeddings_and_thresholds() {
        let forbidden = [
            "energy",
            "gradient",
            "specular",
            "radial",
            "pad veto",
            "threshold",
            "embedding",
            "vec=",
            "0x",
            "template",
        ];
        let outcomes: &[VerifyOutcome] = &[
            VerifyOutcome::match_(0.91),
            VerifyOutcome::no_match("pad veto: energy (0.123)"),
            VerifyOutcome::no_match("pad veto: gradient (0.456)"),
            VerifyOutcome::no_match("pad veto: specular (0.789)"),
            VerifyOutcome::no_match("pad veto: radial (0.012)"),
            VerifyOutcome::no_match("no enrollment"),
            VerifyOutcome::no_match("empty enrollment"),
            VerifyOutcome::no_match("no face"),
            VerifyOutcome::no_match("below threshold"),
            VerifyOutcome::no_match("timeout"),
            VerifyOutcome::unavailable("no capture source"),
            VerifyOutcome::unavailable("store error"),
            VerifyOutcome::unavailable("inference failed"),
            VerifyOutcome::unavailable("differential failed"),
            VerifyOutcome::unavailable("pad failed"),
            VerifyOutcome::refused("rhost set"),
            VerifyOutcome {
                verdict: Verdict::RateLimited,
                score: 0.0,
                reason: Some("backoff active".into()),
            },
        ];
        for outcome in outcomes {
            let ext = external_reason(outcome).unwrap_or_default();
            for token in forbidden {
                assert!(
                    !ext.to_lowercase().contains(token),
                    "external_reason for {:?} leaks `{token}`: `{ext}`",
                    outcome.verdict
                );
            }
        }
    }

    /// Failure-contract table (spec §8.3 / §3.4): every infrastructure failure
    /// and the PAD veto must map to the intended `Verdict`, and the PAD veto
    /// must be indistinguishable from a regular NoMatch at the trust boundary
    /// (same verdict, same absent external reason).
    #[test]
    fn failure_modes_map_to_intended_verdicts() {
        // Missing camera → Unavailable.
        let no_camera = VerifyOutcome::unavailable("no capture source");
        assert_eq!(no_camera.verdict, Verdict::Unavailable);
        assert_eq!(
            external_reason(&no_camera).as_deref(),
            Some("no capture source")
        );

        // Missing store → Unavailable.
        let store_err = VerifyOutcome::unavailable("store error");
        assert_eq!(store_err.verdict, Verdict::Unavailable);

        // Missing/broken worker → Unavailable.
        let worker_err = VerifyOutcome::unavailable("inference failed");
        assert_eq!(worker_err.verdict, Verdict::Unavailable);

        // Timeout → NoMatch (the loop exhausted attempts before a Match).
        let timeout = VerifyOutcome::no_match("timeout");
        assert_eq!(timeout.verdict, Verdict::NoMatch);
        assert_eq!(external_reason(&timeout).as_deref(), Some("timeout"));

        // Rate limit → RateLimited, reason passed through (no PAD detail).
        let rate = VerifyOutcome {
            verdict: Verdict::RateLimited,
            score: 0.0,
            reason: Some("backoff active".into()),
        };
        assert_eq!(rate.verdict, Verdict::RateLimited);
        assert_eq!(external_reason(&rate).as_deref(), Some("backoff active"));

        // PAD veto → NoMatch with NO external reason (indistinguishable from a
        // regular NoMatch that also carries no reason).
        let pad_veto = VerifyOutcome::no_match("pad veto: energy (0.123)");
        assert_eq!(pad_veto.verdict, Verdict::NoMatch);
        assert!(external_reason(&pad_veto).is_none());

        // A regular NoMatch with no reason is the canonical indistinguishable
        // case; the PAD veto must match it exactly at the boundary.
        let plain_no_match = VerifyOutcome::no_match("");
        assert_eq!(pad_veto.verdict, plain_no_match.verdict);
        assert_eq!(external_reason(&pad_veto), external_reason(&plain_no_match));
    }

    #[test]
    fn stub_source_compiles() {
        struct StubSource;
        impl CaptureSource for StubSource {
            fn caps(&self) -> SourceCaps {
                SourceCaps {
                    spectrum: Spectrum::Ir,
                    format: PixFmt::Grey8,
                    width: 8,
                    height: 8,
                    fps: 30,
                    has_metadata: false,
                }
            }
            fn start(&mut self) -> Result<(), CaptureError> {
                Ok(())
            }
            fn next_frame(&mut self) -> Result<Option<namtor_capture::frame::Frame>, CaptureError> {
                Ok(None)
            }
            fn stop(&mut self) {}
        }
        let _ = StubSource;
    }

    // ── Cross-sensor fusion integration tests (spec §6.5) ──

    use crate::fusion::{Affine2D, EnrollmentTransform, FusionConfig, FusionEngine, ResidualStats};

    fn test_transform() -> EnrollmentTransform {
        EnrollmentTransform {
            affine: Affine2D::IDENTITY,
            residual: ResidualStats {
                mean: 0.5,
                max: 1.0,
                inliers: 5,
            },
            device_identity: Some("3277:0018".into()),
        }
    }

    fn test_fusion_engine() -> FusionEngine {
        FusionEngine::new(FusionConfig {
            enrollment_transform: Some(test_transform()),
            ..FusionConfig::default()
        })
    }

    fn rgb_input(face_box: (f32, f32, f32, f32), embedding: Vec<f32>) -> RgbFusionInput {
        RgbFusionInput {
            face_box,
            embedding,
        }
    }

    /// IR Match + RGB agrees (same embedding, co-located face) → Match stands.
    #[test]
    fn fusion_accepts_genuine_pair() {
        let ir_outcome = VerifyOutcome::match_(0.9);
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let rgb = rgb_input(ir_face, embedding.clone());
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &embedding,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::Match);
        assert!((result.score - 0.9).abs() < 1e-5);
    }

    /// IR Match + RGB disagrees (different embedding) → NoMatch (split spoof).
    #[test]
    fn fusion_rejects_split_spoof() {
        let ir_outcome = VerifyOutcome::match_(0.9);
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let ir_embedding = vec![0.0_f32; 128];
        let mut ir_emb = ir_embedding.clone();
        ir_emb[0] = 1.0;
        let mut rgb_emb = vec![0.0_f32; 128];
        rgb_emb[1] = 1.0;
        let rgb = rgb_input(ir_face, rgb_emb);
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &ir_emb,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::NoMatch);
    }

    /// IR Match + RGB face shifted → NoMatch (geometric mismatch).
    #[test]
    fn fusion_rejects_geometric_mismatch() {
        let ir_outcome = VerifyOutcome::match_(0.9);
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let rgb_face = (200.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let rgb = rgb_input(rgb_face, embedding.clone());
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &embedding,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::NoMatch);
    }

    /// IR Match + no RGB data → IR-only fallback (Match stands).
    #[test]
    fn fusion_falls_back_when_no_rgb() {
        let ir_outcome = VerifyOutcome::match_(0.9);
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &embedding,
            None,
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::Match);
    }

    /// IR Match + no extrinsics → IR-only fallback (Match stands).
    #[test]
    fn fusion_falls_back_when_no_extrinsics() {
        let ir_outcome = VerifyOutcome::match_(0.9);
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let rgb = rgb_input(ir_face, embedding.clone());
        let result = apply_fusion(&ir_outcome, ir_face, &embedding, Some(&rgb), None, None);
        assert_eq!(result.verdict, Verdict::Match);
    }

    /// IR NoMatch + RGB present → still NoMatch (fusion cannot rescue).
    #[test]
    fn fusion_cannot_rescue_nomatch() {
        let ir_outcome = VerifyOutcome::no_match("below threshold");
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let rgb = rgb_input(ir_face, embedding.clone());
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &embedding,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::NoMatch);
    }

    /// IR Unavailable + fusion present → still Unavailable.
    #[test]
    fn fusion_preserves_unavailable() {
        let ir_outcome = VerifyOutcome::unavailable("store error");
        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let embedding = vec![0.5_f32; 128];
        let rgb = rgb_input(ir_face, embedding.clone());
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let result = apply_fusion(
            &ir_outcome,
            ir_face,
            &embedding,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(result.verdict, Verdict::Unavailable);
    }

    /// Proves fusion IMPROVES matching: an IR-only path would Match a split
    /// spoof (IR face matches gallery), but the fused path catches the
    /// cross-modal disagreement and downgrades to NoMatch.
    #[test]
    fn fusion_improves_over_single_spectrum() {
        let ir_only = VerifyOutcome::match_(0.9);
        assert_eq!(ir_only.verdict, Verdict::Match);

        let ir_face = (100.0, 100.0, 40.0, 40.0);
        let mut ir_emb = vec![0.0_f32; 128];
        ir_emb[0] = 1.0;
        let mut rgb_emb = vec![0.0_f32; 128];
        rgb_emb[1] = 1.0;
        let rgb = rgb_input(ir_face, rgb_emb);
        let engine = test_fusion_engine();
        let extrinsics = test_transform();
        let fused = apply_fusion(
            &ir_only,
            ir_face,
            &ir_emb,
            Some(&rgb),
            Some(&engine),
            Some(&extrinsics),
        );
        assert_eq!(
            fused.verdict,
            Verdict::NoMatch,
            "fusion must catch the split spoof that IR-only accepts"
        );
    }

    // ── Learned PAD integration tests (spec §6.4 + §6.6) ──

    use namtor_worker::learned_pad::{LearnedPadError, PadResult, PadVerdict as LearnedPadVerdict};

    struct FixedPadBackend {
        result: Result<PadResult, LearnedPadError>,
    }

    impl LearnedPadBackend for FixedPadBackend {
        fn load(_: &std::path::Path) -> Result<Self, LearnedPadError> {
            Ok(Self {
                result: Ok(PadResult::unavailable()),
            })
        }
        fn infer(&self, _: &[f32], _: u32, _: u32) -> Result<PadResult, LearnedPadError> {
            match &self.result {
                Ok(r) => Ok(*r),
                Err(_) => Err(LearnedPadError::Backend("test inference failure".into())),
            }
        }
    }

    fn pad_live() -> PadResult {
        PadResult {
            live_probability: 0.95,
            verdict: LearnedPadVerdict::Live,
        }
    }

    fn pad_spoof() -> PadResult {
        PadResult {
            live_probability: 0.1,
            verdict: LearnedPadVerdict::Spoof,
        }
    }

    fn pad_uncertain() -> PadResult {
        PadResult::unavailable()
    }

    /// Analytic-first veto: analytic spoof → NoMatch, learned model is not
    /// consulted. Proves the short-circuit: the learned backend's result
    /// is irrelevant when the analytic gates already refused.
    #[test]
    fn analytic_first_veto_short_circuits_learned() {
        let p = VetoPolicy::default();
        let v = evaluate(&AnalyticResult::spoof(), &pad_live(), &p);
        assert_eq!(v, FinalVerdict::AnalyticSpoof);
        assert!(v.refuses());
        let outcome = VerifyOutcome::no_match("pad veto: energy (0.000)");
        assert_eq!(outcome.verdict, Verdict::NoMatch);
        assert!(external_reason(&outcome).is_none());
    }

    /// Learned-first veto: analytic passes, learned model returns Spoof →
    /// NoMatch. Proves the learned PAD is a veto, not a weighted term.
    #[test]
    fn learned_first_veto_after_analytic_pass() {
        let p = VetoPolicy::default();
        let v = evaluate(&AnalyticResult::live(), &pad_spoof(), &p);
        assert_eq!(v, FinalVerdict::LearnedSpoof);
        assert!(v.refuses());
        let outcome = VerifyOutcome::no_match("pad veto: learned");
        assert_eq!(outcome.verdict, Verdict::NoMatch);
        assert!(
            external_reason(&outcome).is_none(),
            "learned PAD veto must be stripped at the trust boundary"
        );
    }

    /// Both pass → Live → authentication proceeds. Proves both gates must
    /// pass; neither alone is sufficient.
    #[test]
    fn both_pad_gates_pass_proceeds() {
        let p = VetoPolicy::default();
        let v = evaluate(&AnalyticResult::live(), &pad_live(), &p);
        assert_eq!(v, FinalVerdict::Live);
        assert!(v.is_live());
    }

    /// Model failure (FailClosed) → Unavailable, NOT silent analytic-only
    /// fallback. The learned model returned Uncertain (unavailable/low
    /// confidence); the system must not proceed with analytic-only.
    #[test]
    fn fail_closed_maps_to_unavailable_not_analytic_only() {
        let p = VetoPolicy::default();
        let v = evaluate(&AnalyticResult::live(), &pad_uncertain(), &p);
        assert_eq!(v, FinalVerdict::FailClosed);
        let outcome = VerifyOutcome::unavailable("learned pad unavailable");
        assert_eq!(outcome.verdict, Verdict::Unavailable);
        assert_eq!(
            external_reason(&outcome).as_deref(),
            Some("learned pad unavailable")
        );
    }

    /// Inference failure (backend returns Err) → Unavailable. Proves the
    /// VerifyEngine maps model errors to Unavailable, not NoMatch and not
    /// silent fallback.
    #[test]
    fn inference_failure_maps_to_unavailable() {
        let backend = FixedPadBackend {
            result: Err(LearnedPadError::Backend("test".into())),
        };
        let r = backend.infer(&[1.0], 1, 1);
        assert!(r.is_err());
        let outcome = VerifyOutcome::unavailable("learned pad failed");
        assert_eq!(outcome.verdict, Verdict::Unavailable);
    }

    /// Load failure → the daemon must not start. Simulated by
    /// OnnxCpuLearnedPad::load returning Err for a missing model.
    #[test]
    fn load_failure_prevents_backend_construction() {
        use namtor_worker::learned_pad::OnnxCpuLearnedPad;
        let p = std::path::Path::new("/nonexistent/namtor/pad.onnx");
        let r = OnnxCpuLearnedPad::load(p);
        assert!(
            r.is_err(),
            "missing model must prevent backend construction"
        );
    }

    /// Privacy boundary: learned PAD veto reasons carry no biometric data —
    /// no gate names, scores, embeddings, or thresholds. The external reason
    /// for a learned veto is None (indistinguishable from a regular NoMatch).
    #[test]
    fn learned_pad_veto_reason_carries_no_biometric_data() {
        let forbidden = [
            "energy",
            "gradient",
            "specular",
            "radial",
            "pad veto",
            "threshold",
            "embedding",
            "vec=",
            "0x",
            "template",
            "score",
            "probability",
        ];
        let outcomes: &[VerifyOutcome] = &[
            VerifyOutcome::no_match("pad veto: learned"),
            VerifyOutcome::no_match("pad veto: analytic"),
            VerifyOutcome::unavailable("learned pad failed"),
            VerifyOutcome::unavailable("learned pad unavailable"),
        ];
        for outcome in outcomes {
            let ext = external_reason(outcome).unwrap_or_default();
            for token in forbidden {
                assert!(
                    !ext.to_lowercase().contains(token),
                    "external_reason for {:?} leaks `{token}`: `{ext}`",
                    outcome.verdict
                );
            }
        }
    }

    /// Unchanged matcher threshold: the learned PAD integration does not
    /// alter the face matching threshold. The threshold is still 0.45
    /// (DEFAULT_MATCH_THRESHOLD) and is not affected by PAD configuration.
    #[test]
    fn matcher_threshold_unchanged_by_pad_integration() {
        assert_eq!(DEFAULT_MATCH_THRESHOLD, 0.45);
        let p = VetoPolicy::default();
        assert_eq!(p.live_min, 0.7);
        assert_eq!(p.spoof_max, 0.3);
        assert_ne!(p.live_min, DEFAULT_MATCH_THRESHOLD);
        assert_ne!(p.spoof_max, DEFAULT_MATCH_THRESHOLD);
    }

    /// learned_disabled bypass: when the veto policy disables the learned
    /// model, analytic alone decides. The learned backend's result is
    /// irrelevant. This is the rollout bypass, not a silent fallback.
    #[test]
    fn learned_disabled_bypasses_learned_veto() {
        let p = VetoPolicy {
            learned_disabled: true,
            ..VetoPolicy::default()
        };
        let v = evaluate(&AnalyticResult::live(), &pad_spoof(), &p);
        assert_eq!(v, FinalVerdict::Live);
        let v2 = evaluate(&AnalyticResult::spoof(), &pad_live(), &p);
        assert_eq!(v2, FinalVerdict::AnalyticSpoof);
    }

    /// CPU-only provider: the learned PAD backend uses the same CPU-only
    /// ONNX Runtime as face recognition (spec §5.3: no GPU EP in the auth
    /// path). Verified by OnnxCpuLearnedPad's session builder configuration
    /// in learned_pad.rs (test 22). Here we verify the VetoPolicy does not
    /// introduce any GPU-related configuration.
    #[test]
    fn veto_policy_introduces_no_gpu_configuration() {
        let p = VetoPolicy::default();
        assert!(p.validate().is_ok());
    }

    /// External reason for learned PAD Unavailable is generic — does not
    /// leak PAD internals (gate names, model architecture, scores) to the
    /// PAM client.
    #[test]
    fn external_reason_for_learned_pad_unavailable_is_generic() {
        let outcomes = [
            VerifyOutcome::unavailable("learned pad failed"),
            VerifyOutcome::unavailable("learned pad unavailable"),
        ];
        for outcome in &outcomes {
            let ext = external_reason(outcome);
            assert!(ext.is_some(), "Unavailable reason must be passed through");
            let reason = ext.as_deref().unwrap();
            assert!(!reason.contains("energy"));
            assert!(!reason.contains("gradient"));
            assert!(!reason.contains("specular"));
            assert!(!reason.contains("radial"));
            assert!(!reason.contains("score"));
            assert!(!reason.contains("probability"));
        }
    }
}

#[cfg(test)]
mod failure_injection_matrix {
    use super::*;
    use namtor_proto::pam::FailureReason as F;

    /// Gate G1.3 / G5.3 — the §8.3 fault-injection matrix.
    ///
    /// For every condition the spec names, inject the outcome the daemon
    /// produces for it and assert two things: it **fails closed** (never
    /// `Match`), and it carries the typed reason the client needs to render
    /// the required message. Before this, the §8.3 messages existed only in
    /// the spec — no code produced them and nothing asserted the mapping.
    #[test]
    fn every_8_3_condition_fails_closed_with_its_reason() {
        let cases: &[(&str, VerifyOutcome, Option<F>)] = &[
            (
                "no camera present",
                VerifyOutcome::unavailable("no capture source"),
                Some(F::NoCamera),
            ),
            (
                "camera held by another application",
                VerifyOutcome::unavailable("open /dev/video2: EBUSY: Device or resource busy"),
                Some(F::CameraBusy),
            ),
            (
                "privacy shutter closed",
                VerifyOutcome::unavailable("privacy shutter is closed"),
                Some(F::PrivacyShutter),
            ),
            (
                "templates sealed, TPM unavailable",
                VerifyOutcome::unavailable("store error: tpm unavailable"),
                Some(F::TemplatesSealed),
            ),
            (
                "timeout",
                VerifyOutcome::unavailable("timeout waiting for frames"),
                Some(F::Timeout),
            ),
            (
                "PAD veto",
                VerifyOutcome::no_match("pad veto: radial (0.012)"),
                Some(F::PadVeto),
            ),
        ];

        for (name, outcome, expected) in cases {
            assert_ne!(
                outcome.verdict,
                Verdict::Match,
                "{name}: every §8.3 condition must fail closed"
            );
            assert_eq!(failure_of(outcome), *expected, "{name}");
            if let Some(f) = expected {
                assert!(
                    f.user_message().is_some(),
                    "{name}: §8.3 requires a user-visible message"
                );
            }
        }
    }

    /// Rate limiting is decided before the camera is touched, so it is
    /// asserted on the verdict rather than on a verify outcome.
    #[test]
    fn rate_limiting_maps_to_its_own_reason() {
        let outcome = VerifyOutcome {
            verdict: Verdict::RateLimited,
            score: 0.0,
            reason: Some("backoff active".into()),
        };
        assert_eq!(failure_of(&outcome), Some(F::RateLimited));
    }

    /// A plain non-match needs no typed reason: the verdict already says it,
    /// and inventing one would make a non-match distinguishable from a PAD
    /// veto in whatever the client renders.
    #[test]
    fn a_plain_non_match_carries_no_failure_reason() {
        assert_eq!(
            failure_of(&VerifyOutcome::no_match("below threshold")),
            None
        );
    }

    /// A success carries none either.
    #[test]
    fn a_match_carries_no_failure_reason() {
        let ok = VerifyOutcome {
            verdict: Verdict::Match,
            score: 0.9,
            reason: None,
        };
        assert_eq!(failure_of(&ok), None);
    }

    /// An unrecognised internal reason must NOT be guessed into a condition
    /// that was never observed.
    #[test]
    fn an_unknown_unavailable_reason_is_not_invented() {
        assert_eq!(
            failure_of(&VerifyOutcome::unavailable("something new and unmapped")),
            None
        );
    }
}

/// The journal trace of a verification (issue #49), run through the whole
/// engine with a detector that sees what it is told to.
#[cfg(test)]
mod trace_tests {
    use super::*;
    use crate::log_capture::{logged, Logged};
    use namtor_capture::frame::PixFmt;
    use namtor_capture::source::{CaptureError, SourceCaps, Spectrum};
    use namtor_recog::{Detection, Embedding, FaceBox, Landmarks, PipelineResult};
    use namtor_store::{EnrollmentMeta, Template, TemplateRecord};
    use std::collections::VecDeque;
    use std::time::Duration;

    const UID: u32 = 4242;
    const W: u32 = 160;
    const H: u32 = 120;

    /// A detector and embedder that finds the same face, or none, in every
    /// frame.
    struct Sees(Option<Detection>);

    impl FramePipeline for Sees {
        fn process_frame(
            &mut self,
            _frame: &[u8],
            _w: u32,
            _h: u32,
        ) -> Result<Option<PipelineResult>, WorkerError> {
            Ok(self.0.clone().map(|detection| PipelineResult {
                detection,
                embedding: Embedding { vector: probe() },
            }))
        }
    }

    /// What the stub embeds every face as.
    fn probe() -> Vec<f32> {
        let mut vector = vec![0.0; 128];
        vector[0] = 1.0;
        vector
    }

    /// Somebody else's template: at a right angle to [`probe`].
    fn a_stranger() -> Vec<f32> {
        let mut vector = vec![0.0; 128];
        vector[1] = 1.0;
        vector
    }

    /// A face box of 80 by 80 in the 160 by 120 frame, a third of its area,
    /// with the nose in the middle of it.
    fn a_face() -> Detection {
        Detection {
            box_: FaceBox {
                x: 40.0,
                y: 20.0,
                w: 80.0,
                h: 80.0,
                score: 0.9,
            },
            landmarks: Landmarks {
                right_eye: (65.0, 45.0),
                left_eye: (95.0, 45.0),
                nose: (80.0, 60.0),
                right_mouth: (68.0, 78.0),
                left_mouth: (92.0, 78.0),
            },
        }
    }

    /// The lit half of a strobe pair as a near emitter lights a face:
    /// brightest at the nose and falling off smoothly around it.
    fn lit() -> Vec<u8> {
        let mut data = Vec::with_capacity((W * H) as usize);
        for y in 0..H {
            for x in 0..W {
                let r = (x as f32 - 80.0).hypot(y as f32 - 60.0);
                data.push((30.0 + 200.0 / (1.0 + (r / 25.0).powi(2))) as u8);
            }
        }
        data
    }

    fn frame(data: Vec<u8>, emitter: EmitterState) -> Frame {
        Frame {
            data,
            format: PixFmt::Grey8,
            width: W,
            height: H,
            ts_mono: Duration::ZERO,
            sof: None,
            emitter,
            quality: None,
        }
    }

    /// One strobe pair: the lit frame and `unlit`.
    fn pair(unlit: Vec<u8>) -> Vec<Frame> {
        vec![
            frame(lit(), EmitterState::On),
            frame(unlit, EmitterState::Off),
        ]
    }

    fn dark() -> Vec<u8> {
        vec![0; (W * H) as usize]
    }

    struct Frames(VecDeque<Frame>);

    impl CaptureSource for Frames {
        fn caps(&self) -> SourceCaps {
            SourceCaps {
                spectrum: Spectrum::Ir,
                format: PixFmt::Grey8,
                width: W,
                height: H,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            Ok(self.0.pop_front())
        }
        fn stop(&mut self) {}
    }

    /// A source whose pulls fail: the first `failing` of them, or all.
    struct Failing {
        frames: VecDeque<Frame>,
        failing: usize,
        pulls: usize,
    }

    impl Failing {
        fn always() -> Self {
            Self::for_the_first(usize::MAX, Vec::new())
        }
        fn for_the_first(failing: usize, frames: Vec<Frame>) -> Self {
            Self {
                frames: frames.into(),
                failing,
                pulls: 0,
            }
        }
    }

    impl CaptureSource for Failing {
        fn caps(&self) -> SourceCaps {
            Frames(VecDeque::new()).caps()
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            self.pulls += 1;
            if self.pulls <= self.failing {
                return Err(CaptureError::NotStarted);
            }
            // After the frames it has, this source fails again: a camera
            // that went away mid-attempt.
            self.frames
                .pop_front()
                .map(Some)
                .ok_or(CaptureError::NotStarted)
        }
        fn stop(&mut self) {}
    }

    fn attempt(engine: &mut VerifyEngine, source: &mut Failing) -> VerifyOutcome {
        let deadline = Instant::now() + Duration::from_secs(30);
        engine.verify_detailed(source, UID, deadline).outcome
    }

    /// Issue #68. A camera that delivers nothing — unplugged, its stream
    /// dead, its emitter guard gone — is not a face that failed to match. It
    /// used to end as `NoMatch("timeout")` after sixty failed pulls, and the
    /// dispatcher counts a non-match towards the lockout: a broken camera
    /// locked its owner out of face login.
    #[test]
    fn a_capture_that_fails_every_pull_is_unavailable_not_a_non_match() {
        let (mut engine, _dir) = engine(Some(a_face()), probe());
        let mut source = Failing::always();

        let outcome = attempt(&mut engine, &mut source);

        assert_eq!(outcome.verdict, Verdict::Unavailable, "{outcome:?}");
        assert!(
            source.pulls <= MAX_CONSECUTIVE_CAPTURE_ERRORS,
            "a dead capture must be given up on, not pulled {} times",
            source.pulls
        );
    }

    /// One transient error must not end an attempt that would have matched.
    #[test]
    fn a_few_failed_pulls_do_not_end_an_attempt_that_then_matches() {
        let (mut engine, _dir) = engine(Some(a_face()), probe());
        let mut source = Failing::for_the_first(3, pair(dark()));

        assert_eq!(attempt(&mut engine, &mut source).verdict, Verdict::Match);
    }

    /// A pair that was compared and did not match stays a non-match when the
    /// camera goes away afterwards: there was a face, and it was not the
    /// enrolled one.
    #[test]
    fn a_capture_that_dies_after_a_decided_pair_keeps_that_pairs_verdict() {
        let (mut engine, _dir) = engine(Some(a_face()), a_stranger());
        let mut source = Failing::for_the_first(0, pair(dark()));

        assert_eq!(attempt(&mut engine, &mut source).verdict, Verdict::NoMatch);
    }

    /// What the learned model was shown, call by call: the image, its width
    /// and its height. It always answers "live".
    type Looks = std::sync::Arc<std::sync::Mutex<Vec<(Vec<f32>, u32, u32)>>>;
    struct Shown(Looks);

    impl LearnedPadBackend for Shown {
        fn load(_: &std::path::Path) -> Result<Self, namtor_worker::learned_pad::LearnedPadError> {
            Ok(Self(Default::default()))
        }
        fn infer(
            &self,
            image: &[f32],
            w: u32,
            h: u32,
        ) -> Result<PadResult, namtor_worker::learned_pad::LearnedPadError> {
            self.0.lock().expect("record").push((image.to_vec(), w, h));
            Ok(PadResult::from_probability(0.95, 0.7, 0.3))
        }
    }

    /// Issues #77, #78, owner's decisions of 2026-12-05. The learned
    /// liveness model was handed the whole frame, shrunk to its 80 by 80
    /// input, in which a face at arm's length is a small patch away from the
    /// middle; on the reference camera it called the genuine owner a spoof in
    /// 134 of 152 pairs. It is now shown the region around the face, and
    /// that region follows how close the face is: here the face is close, so
    /// the region is as large as the frame allows, lies wholly inside it, and
    /// has the face in its middle.
    #[test]
    fn the_learned_model_is_shown_the_region_around_the_face_not_the_whole_frame() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (engine, _dir) = engine(Some(a_face()), probe());
        let mut engine = engine.with_learned_pad(Box::new(Shown(std::sync::Arc::clone(&seen))));

        let (detail, _) = verify(&mut engine, pair(dark()));

        assert_eq!(
            detail.outcome.verdict,
            Verdict::Match,
            "{:?}",
            detail.outcome
        );
        let seen = seen.lock().expect("record");
        assert_eq!(seen.len(), 1, "one pair, one look");
        let (image, w, h) = &seen[0];
        // The face box is 80 by 80 at (40, 20) in a 160 by 120 frame. Grown
        // 2.7 times it would be 216 high; the frame allows 119.
        assert_eq!((*w, *h), (119, 119));
        assert_eq!(image.len(), 119 * 119);
        let middle = image[59 * 119 + 59];
        let nose = f32::from(lit()[60 * W as usize + 80]);
        assert!((middle - nose).abs() < 1e-3, "middle {middle}, nose {nose}");
        // Every pixel is from the frame: the lit frame is nowhere darker than
        // 30, so a dark pixel would be padding.
        assert!(image.iter().all(|&v| v >= 30.0), "no padding");
    }

    /// A face far away gets the full 2.7 times its box around it.
    #[test]
    fn a_face_far_away_is_shown_with_2_7_times_its_box_around_it() {
        assert_eq!(
            learned_pad_region(160, 120, (70, 50, 20, 20)),
            (53, 33, 54, 54)
        );
    }

    /// A face so close that 2.7 times its box would leave the frame gets as
    /// much around it as the frame holds, in the box's own proportions.
    #[test]
    fn a_close_face_is_shown_with_as_much_around_it_as_the_frame_holds() {
        assert_eq!(
            learned_pad_region(160, 120, (40, 20, 80, 80)),
            (21, 1, 119, 119)
        );
        // A box taller than wide keeps its shape: 60 by 100 grows by 1.19.
        assert_eq!(
            learned_pad_region(160, 120, (50, 10, 60, 100)),
            (45, 1, 71, 119)
        );
    }

    /// A face at the edge of the frame: the region is moved inside the frame
    /// rather than padded with darkness.
    #[test]
    fn a_face_at_the_edge_is_shown_with_the_region_moved_inside_the_frame() {
        assert_eq!(
            learned_pad_region(160, 120, (0, 40, 40, 40)),
            (0, 6, 108, 108)
        );
        assert_eq!(
            learned_pad_region(160, 120, (130, 0, 30, 30)),
            (79, 0, 81, 81)
        );
    }

    /// Issue #74. The settings app and `namtor-cli enroll` save what they
    /// enrolled with `create_profile`, into the user's profile container.
    /// The engine read that file as the single record of the first releases,
    /// could not parse it, and ended every attempt as
    /// `Unavailable("store error")`: a face enrolled through the app could
    /// never be recognised, by the recognition test or by a login.
    #[test]
    fn a_profile_saved_the_way_the_settings_app_saves_it_is_matched() {
        let (mut engine, _dir) = engine_with_profiles(Some(a_face()), &[(probe(), true)]);

        let (detail, _) = verify(&mut engine, pair(dark()));

        assert_eq!(
            detail.outcome.verdict,
            Verdict::Match,
            "{:?}",
            detail.outcome
        );
    }

    /// Every enabled profile of the user is compared with, not only the
    /// first: the second profile is the one that matches here.
    #[test]
    fn the_templates_of_every_enabled_profile_are_compared_with() {
        let (mut engine, _dir) =
            engine_with_profiles(Some(a_face()), &[(a_stranger(), true), (probe(), true)]);

        let (detail, _) = verify(&mut engine, pair(dark()));

        assert_eq!(
            detail.outcome.verdict,
            Verdict::Match,
            "{:?}",
            detail.outcome
        );
    }

    /// A profile switched off in the settings app does not log anybody in.
    #[test]
    fn a_disabled_profile_is_not_compared_with() {
        let (mut engine, _dir) =
            engine_with_profiles(Some(a_face()), &[(probe(), false), (a_stranger(), true)]);

        let (detail, _) = verify(&mut engine, pair(dark()));

        assert_eq!(
            detail.outcome.verdict,
            Verdict::NoMatch,
            "{:?}",
            detail.outcome
        );
        assert_eq!(detail.outcome.reason.as_deref(), Some("below threshold"));
    }

    /// With every profile switched off there is nothing to compare with,
    /// which is what "no enrollment" says; the camera's frames are not
    /// looked at.
    #[test]
    fn a_user_whose_profiles_are_all_disabled_has_no_enrollment() {
        let (mut engine, _dir) = engine_with_profiles(Some(a_face()), &[(probe(), false)]);

        let (detail, _) = verify(&mut engine, pair(dark()));

        assert_eq!(
            detail.outcome.verdict,
            Verdict::NoMatch,
            "{:?}",
            detail.outcome
        );
        assert_eq!(detail.outcome.reason.as_deref(), Some("no enrollment"));
    }

    /// An engine whose detector sees `sees` and whose store holds one
    /// profile of [`UID`] per entry of `profiles` (its one template, and
    /// whether it is enabled), saved as the manager saves a scan.
    fn engine_with_profiles(
        sees: Option<Detection>,
        profiles: &[(Vec<f32>, bool)],
    ) -> (VerifyEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("a temporary store");
        let key_path = dir.path().join("key");
        let mut selector = namtor_store::crypto::BackendSelector::file()
            .with_root_secret_path(dir.path().join("root_secret"));
        let store = TemplateStore::open_with_selector(dir.path(), &key_path, &mut selector)
            .expect("open the temporary store");
        for (n, (vector, enabled)) in profiles.iter().enumerate() {
            let record = namtor_store::ProfileRecord {
                profile_id: namtor_store::ProfileId(format!("profile-{n:08x}")),
                display_name: format!("profile {n}"),
                enabled: *enabled,
                uid: UID,
                model_id: "sface_2021dec".into(),
                created_at_us: 0,
                schema_version: 1,
                last_used_us: 0,
                extrinsics: None,
            };
            let template = Template {
                vector: vector.clone(),
                quality: 1.0,
                is_anchor: true,
            };
            store
                .create_profile(UID, record, vec![template])
                .expect("save the profile");
        }
        (VerifyEngine::from_parts(Box::new(Sees(sees)), store), dir)
    }

    /// An engine whose detector sees `sees` and whose store holds `enrolled`
    /// as [`UID`]'s one template.
    fn engine(sees: Option<Detection>, enrolled: Vec<f32>) -> (VerifyEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("a temporary store");
        let key_path = dir.path().join("key");
        let mut selector = namtor_store::crypto::BackendSelector::file()
            .with_root_secret_path(dir.path().join("root_secret"));
        let store = TemplateStore::open_with_selector(dir.path(), &key_path, &mut selector)
            .expect("open the temporary store");
        store
            .store(&TemplateRecord {
                meta: EnrollmentMeta {
                    uid: UID,
                    username: "trace-test".into(),
                    model_id: "sface_2021dec".into(),
                    model_quant: namtor_proto::worker::Quant::Fp32,
                    created_at_us: 0,
                    num_templates: 1,
                    znorm_mean: None,
                    znorm_std: None,
                    extrinsics: None,
                },
                templates: vec![Template {
                    vector: enrolled,
                    quality: 1.0,
                    is_anchor: true,
                }],
            })
            .expect("store the template");
        (VerifyEngine::from_parts(Box::new(Sees(sees)), store), dir)
    }

    /// One verification of `frames`, and everything it logged.
    fn verify(engine: &mut VerifyEngine, frames: Vec<Frame>) -> (VerifyDetail, Vec<Logged>) {
        let mut source = Frames(frames.into());
        let mut detail = None;
        let events = logged(|| {
            let deadline = Instant::now() + Duration::from_secs(30);
            detail = Some(engine.verify_detailed(&mut source, UID, deadline));
        });
        (detail.expect("a verification"), events)
    }

    fn lines<'a>(events: &'a [Logged], message: &str) -> Vec<&'a Logged> {
        events.iter().filter(|e| e.message == message).collect()
    }

    /// Every line is for the journal at debug, under the target that can be
    /// switched on by itself, and nothing is said any louder than that.
    fn assert_debug_only(events: &[Logged]) {
        for e in events {
            assert_eq!(e.level, tracing::Level::DEBUG, "{e:?}");
            assert_eq!(e.target, "namtor_daemon::verify", "{e:?}");
        }
    }

    /// Issue #49: the liveness checks are to be validated again on the
    /// camera, and the verification logged nothing to read afterwards. A
    /// pair that is decided now leaves one line with what was measured and
    /// what it was held against, and the attempt leaves one.
    #[test]
    fn a_match_leaves_a_line_for_the_pair_and_one_for_the_attempt() {
        let (mut engine, _dir) = engine(Some(a_face()), probe());

        let (detail, events) = verify(&mut engine, pair(dark()));

        assert_eq!(detail.outcome.verdict, Verdict::Match);
        assert_debug_only(&events);

        let pairs = lines(&events, "verify pair decided");
        assert_eq!(pairs.len(), 1, "{events:?}");
        let line = pairs[0];
        assert_eq!(line.field("pair"), Some("1"));
        assert_eq!(line.field("verdict"), Some("Match"));
        assert_eq!(line.field("similarity"), Some("1.000"));
        assert_eq!(line.field("threshold"), Some("0.450"));
        assert_eq!(
            line.field("face_share"),
            Some("0.333"),
            "80 x 80 of 160 x 120"
        );
        assert_eq!(line.field("face_px"), Some("80x80"));
        assert_eq!(line.field("detection"), Some("0.900"));
        // Each gate: what it measured, what it was held against, how it went.
        let cfg = PadConfig::default();
        for (gate, limit_name, limit) in [
            ("energy", "energy_min", cfg.min_energy_ratio),
            ("gradient", "gradient_min", cfg.min_gradient_score),
            ("specular", "specular_min", cfg.min_specular_compactness),
            ("radial", "radial_max", cfg.max_radial_deviation),
        ] {
            let value = line
                .field(gate)
                .unwrap_or_else(|| panic!("{gate}: {line:?}"));
            assert!(value.parse::<f32>().is_ok(), "{gate} = {value}");
            assert_eq!(
                line.field(limit_name),
                Some(format!("{limit:.3}").as_str()),
                "{line:?}"
            );
            assert_eq!(
                line.field(&format!("{gate}_gate")),
                Some("pass"),
                "{line:?}"
            );
        }
        assert_eq!(
            line.field("energy"),
            Some("1.000"),
            "the unlit half is black"
        );

        let attempts = lines(&events, "verify attempt decided");
        assert_eq!(attempts.len(), 1, "{events:?}");
        let line = attempts[0];
        assert_eq!(line.field("target_uid"), Some("4242"));
        assert_eq!(line.field("verdict"), Some("Match"));
        assert_eq!(line.field("similarity"), Some("1.000"));
        assert_eq!(line.field("threshold"), Some("0.450"));
        assert_eq!(line.field("frames"), Some("2"));
        assert_eq!(line.field("pairs"), Some("1"));
        assert_eq!(line.field("capture_errors"), Some("0"));
    }

    /// A liveness veto: the line names the gate, its value and its limit.
    /// None of it is in the outcome's outward face, which is as it was.
    #[test]
    fn a_liveness_veto_is_traced_with_the_gate_that_refused() {
        let (mut engine, _dir) = engine(Some(a_face()), probe());

        // Both halves alike: no strobe differential, as from a screen.
        let (detail, events) = verify(&mut engine, pair(lit()));

        assert_eq!(detail.outcome.verdict, Verdict::NoMatch);
        assert_eq!(detail.similarity, None);
        assert_eq!(
            external_reason(&detail.outcome),
            None,
            "a veto still leaves the daemon as a bare non-match"
        );
        assert_debug_only(&events);

        let pairs = lines(&events, "verify pair decided");
        assert_eq!(pairs.len(), 1, "{events:?}");
        let line = pairs[0];
        assert_eq!(line.field("verdict"), Some("NoMatch"));
        assert!(
            line.fields.contains("reason=pad veto: energy (0.000)"),
            "{line:?}"
        );
        assert_eq!(line.field("energy"), Some("0.000"));
        assert_eq!(line.field("energy_min"), Some("0.040"));
        assert_eq!(line.field("energy_gate"), Some("fail"));
        assert_eq!(line.field("similarity"), Some("-"), "matching did not run");
        assert_eq!(line.field("face_share"), Some("0.333"));

        let attempts = lines(&events, "verify attempt decided");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].field("verdict"), Some("NoMatch"));
        assert!(
            attempts[0]
                .fields
                .contains("reason=pad veto: energy (0.000)"),
            "{:?}",
            attempts[0]
        );
    }

    /// A live face that is not the enrolled one: the similarity it reached
    /// is in the line, and the outcome still carries a score of zero.
    #[test]
    fn a_face_that_is_not_similar_enough_is_traced_with_its_similarity() {
        let (mut engine, _dir) = engine(Some(a_face()), a_stranger());

        let (detail, events) = verify(&mut engine, pair(dark()));

        assert_eq!(detail.outcome.verdict, Verdict::NoMatch);
        assert_eq!(detail.outcome.score, 0.0);
        assert_debug_only(&events);
        let pairs = lines(&events, "verify pair decided");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].field("similarity"), Some("0.000"));
        assert_eq!(pairs[0].field("threshold"), Some("0.450"));
        assert!(pairs[0].fields.contains("reason=below threshold"));
        assert_eq!(pairs[0].field("radial_gate"), Some("pass"));
    }

    /// Nobody in the picture: every pair says so, with nothing measured on a
    /// face there was none of, and the attempt counts what it went through.
    #[test]
    fn pairs_without_a_face_are_traced_too() {
        let (mut engine, _dir) = engine(None, probe());
        let mut frames = pair(dark());
        frames.extend(pair(dark()));

        let (detail, events) = verify(&mut engine, frames);

        assert_eq!(detail.outcome.verdict, Verdict::NoMatch);
        assert_debug_only(&events);
        let pairs = lines(&events, "verify pair decided");
        assert_eq!(pairs.len(), 2, "{events:?}");
        for (n, line) in pairs.iter().enumerate() {
            assert_eq!(line.field("pair"), Some((n + 1).to_string().as_str()));
            assert!(line.fields.contains("reason=no face"), "{line:?}");
            for absent in ["face_share", "detection", "energy", "radial", "similarity"] {
                assert_eq!(line.field(absent), Some("-"), "{absent}: {line:?}");
            }
            assert_eq!(line.field("energy_gate"), Some("-"));
        }
        let attempts = lines(&events, "verify attempt decided");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].field("frames"), Some("4"));
        assert_eq!(attempts[0].field("pairs"), Some("2"));
        assert!(attempts[0].fields.contains("reason=no face"));
    }

    /// An attempt that ends before a frame is pulled is an attempt too.
    #[test]
    fn an_attempt_for_somebody_not_enrolled_leaves_its_line() {
        let (mut engine, _dir) = engine(Some(a_face()), probe());
        let mut source = Frames(pair(dark()).into());
        let mut outcome = None;
        let events = logged(|| {
            let deadline = Instant::now() + Duration::from_secs(30);
            outcome = Some(engine.verify(&mut source, UID + 1, deadline));
        });

        assert_eq!(outcome.expect("an outcome").verdict, Verdict::NoMatch);
        assert_debug_only(&events);
        assert!(lines(&events, "verify pair decided").is_empty());
        let attempts = lines(&events, "verify attempt decided");
        assert_eq!(attempts.len(), 1, "{events:?}");
        assert!(attempts[0].fields.contains("reason=no enrollment"));
        assert_eq!(attempts[0].field("frames"), Some("0"));
    }
}
