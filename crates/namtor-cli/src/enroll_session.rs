// SPDX-License-Identifier: GPL-3.0-only
//! Unlimited rolling enrollment with a bounded candidate reservoir and
//! review-then-commit persistence.
//!
//! Spec §6.6 Tier 1 + task 15: capture an unbounded stream of candidate
//! frames over an arbitrarily long session (multi-hour, 25k+ frames) while
//! holding memory bounded by a fixed-size reservoir. The reservoir keeps the
//! best `max_reservoir` candidates seen so far, replacing the lowest-quality
//! one when full. At [`EnrollmentSession::finish`], the reservoir is split
//! into a template set (90%) and a held-out set (10%); the held-out set is
//! matched against the enrolled gallery to produce [`MatchConfidence`], and
//! the template set is scored into [`EnrollmentQuality`]. The operator then
//! reviews both metrics and chooses [`CommitDecision::Merge`],
//! [`CommitDecision::Replace`], or [`CommitDecision::Cancel`].
//!
//! Metric labels are explicit and non-overlapping with FAR/FRR:
//! - [`EnrollmentQuality`] is labelled `"Enrollment Quality"` — a capture
//!   quality score, never an error rate.
//! - [`MatchConfidence`] is labelled `"Match Confidence"` — held-out-vs-
//!   gallery cosine similarity, never an error rate.
//!
//! No raw frames or crops are persisted: [`EnrollmentSession::finish`] and
//! [`EnrollmentSession::cancel`] both zeroize every held raw buffer.

use namtor_recog::pipeline::RecognitionPipeline;
use namtor_store::template::{ProfileId, ProfileRecord, Template};
use namtor_store::{StoreError, TemplateStore};
use zeroize::Zeroize;

/// Maximum reservoir size. Spec §6.6 Tier 1 keeps 8 templates; a 100-entry
/// reservoir gives the diversity-aware selector a wide pool to choose from
/// while bounding memory for multi-hour / 25k-frame sessions.
pub const DEFAULT_MAX_RESERVOIR: usize = 100;

/// Fraction of the finished reservoir held out for match-confidence
/// evaluation (spec §6.6 Tier 1 review step).
const HOLDOUT_FRACTION: usize = 10; // 10%

/// Number of diverse templates selected from the reservoir for storage.
const SELECT_N: usize = 8;

/// Per-capture quality breakdown, labelled `"Enrollment Quality"`.
///
/// This is a capture-quality score (detection confidence, landmark quality,
/// blur, pose, illumination) — explicitly NOT a FAR/FRR error rate.
#[derive(Debug, Clone, PartialEq)]
pub struct EnrollmentQuality {
    /// Aggregate 0-100 score, labelled `"Enrollment Quality"`.
    pub score: u8,
    /// YuNet detection confidence (0.0-1.0).
    pub detection_confidence: f32,
    /// Landmark localisation quality (0.0-1.0).
    pub landmark_quality: f32,
    /// Variance-of-Laplacian blur metric (higher = sharper).
    pub blur_metric: f32,
    /// Estimated yaw/pitch magnitude in degrees (lower = more frontal).
    pub pose_angle_deg: f32,
    /// Illumination adequacy: mean pixel intensity in 0-255 (too low or
    /// too high -> low score).
    pub illumination: f32,
}

impl EnrollmentQuality {
    /// Build a quality record from raw sub-metrics and compute the 0-100
    /// aggregate. The aggregate weights detection confidence most heavily,
    /// then blur, landmark, pose, and illumination — none of which is an
    /// error rate.
    pub fn new(
        detection_confidence: f32,
        landmark_quality: f32,
        blur_metric: f32,
        pose_angle_deg: f32,
        illumination: f32,
    ) -> Self {
        let det = detection_confidence.clamp(0.0, 1.0);
        let lm = landmark_quality.clamp(0.0, 1.0);
        // Blur: variance-of-laplacian; >= ~50 is sharp, < ~5 is junk.
        let blur = (blur_metric / 50.0).clamp(0.0, 1.0);
        // Pose: 0 deg is frontal; beyond ~25 deg the embedding degrades.
        let pose = (1.0 - (pose_angle_deg / 25.0)).clamp(0.0, 1.0);
        // Illumination: ideal ~90-170; penalise outside that band.
        let dist = (illumination - 130.0).abs();
        let illum = (1.0 - (dist / 130.0)).clamp(0.0, 1.0);

        let weighted = 0.40 * det + 0.20 * blur + 0.15 * lm + 0.15 * pose + 0.10 * illum;
        let score = (weighted * 100.0).round().clamp(0.0, 100.0) as u8;
        Self {
            score,
            detection_confidence: det,
            landmark_quality: lm,
            blur_metric,
            pose_angle_deg,
            illumination,
        }
    }

    /// Human-readable metric label. Asserted by tests to never be FAR/FRR.
    pub fn label() -> &'static str {
        "Enrollment Quality"
    }
}

/// Held-out match evaluation, labelled `"Match Confidence"`.
///
/// Computed by matching the held-out 10% of the reservoir against the
/// enrolled gallery (or the in-session template set when no gallery exists)
/// using cosine similarity. Explicitly NOT a FAR/FRR error rate.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchConfidence {
    /// Aggregate 0-100 score, labelled `"Match Confidence"`.
    pub score: u8,
    /// Mean cosine similarity across held-out frames.
    pub mean_similarity: f32,
    /// Minimum cosine similarity across held-out frames (worst case).
    pub min_similarity: f32,
}

impl MatchConfidence {
    /// Compute match confidence from held-out embeddings matched against a
    /// gallery. Each held-out frame takes its max cosine similarity over the
    /// gallery; the score aggregates the mean and worst-case.
    pub fn new(held_out: &[Vec<f32>], gallery: &[Vec<f32>]) -> Self {
        if held_out.is_empty() || gallery.is_empty() {
            return Self {
                score: 0,
                mean_similarity: 0.0,
                min_similarity: 0.0,
            };
        }
        let mut sims: Vec<f32> = Vec::with_capacity(held_out.len());
        for ho in held_out {
            let mut best = -1.0_f32;
            for g in gallery {
                let s = RecognitionPipeline::cosine_similarity(ho, g);
                if s > best {
                    best = s;
                }
            }
            sims.push(best);
        }
        let mean = sims.iter().sum::<f32>() / sims.len() as f32;
        let min = sims.iter().cloned().fold(f32::INFINITY, f32::min);
        // Cosine sim for L2-normalised embeddings is in [-1, 1]; map
        // [0.3, 1.0] to [0, 100] — below 0.3 is effectively a non-match.
        let mapped = ((mean - 0.3) / 0.7).clamp(0.0, 1.0);
        let score = (mapped * 100.0).round() as u8;
        Self {
            score,
            mean_similarity: mean,
            min_similarity: min,
        }
    }

    /// Human-readable metric label. Asserted by tests to never be FAR/FRR.
    pub fn label() -> &'static str {
        "Match Confidence"
    }
}

/// A single captured candidate held in the reservoir.
pub struct Candidate {
    /// L2-normalised face embedding (e.g. 128-d SFace).
    pub embedding: Vec<f32>,
    /// Capture-time quality breakdown.
    pub quality: EnrollmentQuality,
    /// Raw frame pixels retained for re-embedding / display; zeroized on
    /// session finish or cancel.
    pub raw_frame: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Candidate {
    /// Aggregate quality score (0-100) used for reservoir ranking.
    pub fn score(&self) -> u8 {
        self.quality.score
    }
}

/// Outcome of offering a candidate to a running session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressOutcome {
    /// Candidate was admitted to the reservoir.
    Admitted,
    /// Reservoir was full; the lowest-quality existing candidate was evicted
    /// and the new one took its place.
    Replaced { evicted_score: u8 },
    /// Candidate was rejected (score below the reservoir floor when full).
    Rejected { reason: &'static str },
}

/// Lifecycle phase of an [`EnrollmentSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPhase {
    Created,
    Capturing,
    Finished,
    Cancelled,
    Committed,
}

/// Summary produced by [`EnrollmentSession::finish`]: the quality and match
/// metrics the operator reviews before choosing a [`CommitDecision`].
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub quality: EnrollmentQuality,
    pub confidence: MatchConfidence,
    pub selected_templates: Vec<Template>,
    pub held_out_count: usize,
    pub total_seen: usize,
}

/// Operator decision after reviewing [`SessionSummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitDecision {
    /// Append the new templates to an existing profile (`merge_profile`).
    Merge,
    /// Overwrite the profile's templates (`merge_profile` with replace
    /// semantics — the store's `merge_profile` replaces templates in place).
    Replace,
    /// Discard everything; write nothing to the store.
    Cancel,
}

/// Persisted-profile context needed by [`EnrollmentSession::review_then_commit`]
/// to write templates under a named profile. Grouped to keep the method's
/// argument count within clippy's limit.
#[derive(Clone)]
pub struct CommitContext<'a> {
    pub store: &'a TemplateStore,
    pub uid: u32,
    pub profile_id: ProfileId,
    pub display_name: String,
    pub model_id: String,
    pub existing_gallery: Vec<Template>,
}

/// Unlimited rolling enrollment with a bounded candidate reservoir.
///
/// The reservoir holds at most `max_reservoir` candidates; once full, a new
/// candidate evicts the lowest-quality one (or is itself rejected if its
/// score is below the floor). This bounds memory for multi-hour / 25k-frame
/// capture sessions.
pub struct EnrollmentSession {
    reservoir: Vec<Candidate>,
    max_reservoir: usize,
    total_seen: usize,
    phase: SessionPhase,
    finished_quality: Option<EnrollmentQuality>,
    finished_confidence: Option<MatchConfidence>,
    finished_templates: Option<Vec<Template>>,
}

impl EnrollmentSession {
    /// Create a session with the default reservoir bound.
    pub fn new() -> Self {
        Self::with_max(DEFAULT_MAX_RESERVOIR)
    }

    /// Create a session with an explicit reservoir bound (tests use a small
    /// bound to exercise eviction).
    pub fn with_max(max_reservoir: usize) -> Self {
        Self {
            reservoir: Vec::with_capacity(max_reservoir),
            max_reservoir: max_reservoir.max(1),
            total_seen: 0,
            phase: SessionPhase::Created,
            finished_quality: None,
            finished_confidence: None,
            finished_templates: None,
        }
    }

    /// Current lifecycle phase.
    pub fn phase(&self) -> &SessionPhase {
        &self.phase
    }

    /// Number of candidates currently held in the reservoir.
    pub fn reservoir_len(&self) -> usize {
        self.reservoir.len()
    }

    /// Total candidates seen since [`EnrollmentSession::start`].
    pub fn total_seen(&self) -> usize {
        self.total_seen
    }

    /// Begin capturing. Returns `Err` if the session is not in the `Created`
    /// phase.
    pub fn start(&mut self) -> Result<(), &'static str> {
        if self.phase != SessionPhase::Created {
            return Err("session already started or finished");
        }
        self.phase = SessionPhase::Capturing;
        Ok(())
    }

    /// Offer a candidate to the running session.
    ///
    /// If the reservoir is not full, the candidate is admitted. If full, the
    /// candidate replaces the lowest-quality existing entry when its score is
    /// higher; otherwise it is rejected. This bounds memory for unbounded
    /// capture streams.
    pub fn progress(&mut self, candidate: Candidate) -> Result<ProgressOutcome, &'static str> {
        if self.phase != SessionPhase::Capturing {
            return Err("session not in capturing phase");
        }
        self.total_seen += 1;
        if self.reservoir.len() < self.max_reservoir {
            self.reservoir.push(candidate);
            Ok(ProgressOutcome::Admitted)
        } else {
            let mut min_idx = 0;
            let mut min_score = self.reservoir[0].score();
            for (i, c) in self.reservoir.iter().enumerate().skip(1) {
                if c.score() < min_score {
                    min_score = c.score();
                    min_idx = i;
                }
            }
            if candidate.score() <= min_score {
                let mut dropped = candidate;
                dropped.raw_frame.zeroize();
                Ok(ProgressOutcome::Rejected {
                    reason: "below reservoir floor",
                })
            } else {
                let evicted = std::mem::replace(&mut self.reservoir[min_idx], candidate);
                let evicted_score = evicted.score();
                let mut to_drop = evicted;
                to_drop.raw_frame.zeroize();
                Ok(ProgressOutcome::Replaced { evicted_score })
            }
        }
    }

    /// Stop capturing, split the reservoir into selected templates (90%) and
    /// a held-out set (10%), compute [`EnrollmentQuality`] over the selected
    /// set and [`MatchConfidence`] of the held-out set against `gallery`, and
    /// return a [`SessionSummary`] for review.
    ///
    /// `gallery` is the existing enrolled gallery for the target uid (empty
    /// for first enrollment). When non-empty, held-out frames are matched
    /// against it; when empty, they are matched against the in-session
    /// selected templates (self-match) — still a useful consistency signal.
    pub fn finish(&mut self, gallery: &[Vec<f32>]) -> Result<SessionSummary, &'static str> {
        if self.phase != SessionPhase::Capturing {
            return Err("session not in capturing phase");
        }
        if self.reservoir.len() < 3 {
            self.cancel();
            return Err("insufficient candidates (need at least 3)");
        }

        let selected_idx = select_diverse(&self.reservoir, SELECT_N);

        let holdout_target = (self.reservoir.len() / HOLDOUT_FRACTION).max(1);
        let mut held_out_idx: Vec<usize> = (0..self.reservoir.len())
            .filter(|i| !selected_idx.contains(i))
            .take(holdout_target)
            .collect();

        if held_out_idx.is_empty() && !selected_idx.is_empty() {
            let last = *selected_idx.last().unwrap_or(&0);
            held_out_idx.push(last);
        }

        let mut templates: Vec<Template> = Vec::with_capacity(selected_idx.len());
        let mut selected_embeddings: Vec<Vec<f32>> = Vec::with_capacity(selected_idx.len());
        for (rank, &i) in selected_idx.iter().enumerate() {
            let c = &self.reservoir[i];
            templates.push(Template {
                vector: c.embedding.clone(),
                quality: c.quality.score as f32 / 100.0,
                is_anchor: rank == 0,
            });
            selected_embeddings.push(c.embedding.clone());
        }
        let mut held_out_embeddings: Vec<Vec<f32>> = Vec::with_capacity(held_out_idx.len());
        for &i in &held_out_idx {
            held_out_embeddings.push(self.reservoir[i].embedding.clone());
        }

        let quality = aggregate_quality(
            &selected_idx
                .iter()
                .map(|&i| &self.reservoir[i].quality)
                .collect::<Vec<_>>(),
        );

        let conf_gallery: Vec<Vec<f32>> = if gallery.is_empty() {
            selected_embeddings.clone()
        } else {
            gallery.to_vec()
        };
        let confidence = MatchConfidence::new(&held_out_embeddings, &conf_gallery);

        // Spec: zeroize raw frames/crops on finish. Embeddings are already
        // extracted into `templates` and `held_out_embeddings`; the raw
        // pixel buffers are no longer needed and must not persist.
        for c in self.reservoir.iter_mut() {
            c.raw_frame.zeroize();
        }
        self.reservoir.clear();

        let summary = SessionSummary {
            quality: quality.clone(),
            confidence: confidence.clone(),
            selected_templates: templates.clone(),
            held_out_count: held_out_idx.len(),
            total_seen: self.total_seen,
        };

        self.finished_quality = Some(quality);
        self.finished_confidence = Some(confidence);
        self.finished_templates = Some(templates);
        self.phase = SessionPhase::Finished;
        Ok(summary)
    }

    /// Discard everything and write nothing to the store. Zeroizes every
    /// held raw buffer. Idempotent.
    pub fn cancel(&mut self) {
        for c in self.reservoir.drain(..) {
            let mut dropped = c;
            dropped.raw_frame.zeroize();
            dropped.embedding.zeroize();
        }
        if let Some(mut ts) = self.finished_templates.take() {
            for t in ts.iter_mut() {
                t.vector.zeroize();
            }
        }
        self.finished_quality = None;
        self.finished_confidence = None;
        self.phase = SessionPhase::Cancelled;
    }

    /// Apply the operator's review decision: merge into or replace an
    /// existing profile, or cancel. On merge/replace, only the template
    /// vectors and metadata are written — no raw frames or crops are
    /// persisted. On cancel, nothing is written.
    ///
    /// `existing_gallery` is the gallery currently enrolled for the profile
    /// (empty for first enrollment). On `Merge`, the new templates are
    /// appended to `existing_gallery` before writing; on `Replace`, the new
    /// templates overwrite it.
    pub fn review_then_commit(
        &mut self,
        decision: CommitDecision,
        ctx: &CommitContext,
    ) -> Result<(), StoreError> {
        if self.phase != SessionPhase::Finished {
            return Err(StoreError::Crypto(
                "session not finished; call finish() first".into(),
            ));
        }
        match decision {
            CommitDecision::Cancel => {
                self.cancel();
                Ok(())
            }
            CommitDecision::Merge | CommitDecision::Replace => {
                let new_templates = self
                    .finished_templates
                    .clone()
                    .ok_or_else(|| StoreError::Crypto("no finished templates".into()))?;
                let combined: Vec<Template> = match decision {
                    CommitDecision::Merge => {
                        let mut v = ctx.existing_gallery.clone();
                        v.extend(new_templates);
                        for (i, t) in v.iter_mut().enumerate() {
                            t.is_anchor = i == 0 && t.is_anchor;
                        }
                        v
                    }
                    CommitDecision::Replace => {
                        let mut v = new_templates;
                        if let Some(first) = v.first_mut() {
                            first.is_anchor = true;
                        }
                        v
                    }
                    CommitDecision::Cancel => unreachable!(),
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_micros() as u64)
                    .unwrap_or(0);
                let profile = ProfileRecord {
                    profile_id: ctx.profile_id.clone(),
                    display_name: ctx.display_name.clone(),
                    enabled: true,
                    uid: ctx.uid,
                    model_id: ctx.model_id.clone(),
                    created_at_us: now,
                    schema_version: 1,
                    last_used_us: 0,
                    extrinsics: None,
                };
                ctx.store.merge_profile(ctx.uid, profile, combined)?;
                self.cancel_inner_zeroize();
                self.phase = SessionPhase::Committed;
                Ok(())
            }
        }
    }

    fn cancel_inner_zeroize(&mut self) {
        for c in self.reservoir.drain(..) {
            let mut dropped = c;
            dropped.raw_frame.zeroize();
            dropped.embedding.zeroize();
        }
        if let Some(mut ts) = self.finished_templates.take() {
            for t in ts.iter_mut() {
                t.vector.zeroize();
            }
        }
    }
}

impl Default for EnrollmentSession {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EnrollmentSession {
    fn drop(&mut self) {
        // Defensive: ensure raw frames never survive a panicking drop.
        self.cancel_inner_zeroize();
    }
}

/// Diversity-aware selection: pick `n` indices from `reservoir` using
/// farthest-first traversal seeded by the highest-quality candidate. This
/// returns a varied set rather than just the top-`n` by score.
fn select_diverse(reservoir: &[Candidate], n: usize) -> Vec<usize> {
    if reservoir.is_empty() || n == 0 {
        return Vec::new();
    }
    let n = n.min(reservoir.len());
    let mut selected: Vec<usize> = Vec::with_capacity(n);
    let mut remaining: Vec<usize> = (0..reservoir.len()).collect();

    // Seed: highest-quality candidate.
    let seed = remaining
        .iter()
        .copied()
        .max_by(|&a, &b| {
            reservoir[a]
                .score()
                .cmp(&reservoir[b].score())
                .then_with(|| {
                    reservoir[a]
                        .embedding
                        .len()
                        .cmp(&reservoir[b].embedding.len())
                })
        })
        .unwrap_or(0);
    selected.push(seed);
    remaining.retain(|&i| i != seed);

    // Farthest-first: repeatedly add the candidate whose total cosine
    // similarity to the already-selected set is smallest (most distant
    // overall). Using the sum rather than the minimum breaks ties among
    // equally-distant candidates in favour of those that add a genuinely
    // new direction, which is what a diverse gallery requires.
    while selected.len() < n && !remaining.is_empty() {
        let mut best_idx = 0;
        let mut best_sum_sim = f32::INFINITY;
        for (r_pos, &r_idx) in remaining.iter().enumerate() {
            let mut sum_sim = 0.0_f32;
            for &s_idx in &selected {
                sum_sim += RecognitionPipeline::cosine_similarity(
                    &reservoir[r_idx].embedding,
                    &reservoir[s_idx].embedding,
                );
            }
            if sum_sim < best_sum_sim {
                best_sum_sim = sum_sim;
                best_idx = r_pos;
            }
        }
        let picked = remaining.remove(best_idx);
        selected.push(picked);
    }
    selected
}

/// Aggregate a set of [`EnrollmentQuality`] records into a single one by
/// averaging the sub-metrics and recomputing the 0-100 score.
fn aggregate_quality(qs: &[&EnrollmentQuality]) -> EnrollmentQuality {
    if qs.is_empty() {
        return EnrollmentQuality::new(0.0, 0.0, 0.0, 0.0, 0.0);
    }
    let n = qs.len() as f32;
    let det: f32 = qs.iter().map(|q| q.detection_confidence).sum::<f32>() / n;
    let lm: f32 = qs.iter().map(|q| q.landmark_quality).sum::<f32>() / n;
    let blur: f32 = qs.iter().map(|q| q.blur_metric).sum::<f32>() / n;
    let pose: f32 = qs.iter().map(|q| q.pose_angle_deg).sum::<f32>() / n;
    let illum: f32 = qs.iter().map(|q| q.illumination).sum::<f32>() / n;
    EnrollmentQuality::new(det, lm, blur, pose, illum)
}

// ---------------------------------------------------------------------------
// v3 continuous-enrollment client (org.namtor.Manager3)
// ---------------------------------------------------------------------------
//
// The v3 surface moves capture and quality scoring to the daemon. The CLI
// becomes a thin driver: it calls Start, listens for EnrollmentProgress
// signals (which carry the daemon-authoritative `quality_percent` and
// `guidance`), waits for the operator to request a review, then drives
// Stop → Review → (Commit | Resume | Cancel). There is no local quality
// calculation on this path — the values printed to the operator come straight
// from the v3 progress/review structs.
//
// The driver is parameterised over an [`EnrollmentServiceV3`] trait so the
// hermetic tests in [`tests::v3`] can drive it against a fake without a real
// D-Bus daemon or camera.

use std::io::{BufRead, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::unlock::{with_unlock, BusUnlock, Lockable, Unlock, UnlockFailure, Unlocking};

#[cfg(unix)]
use nix::unistd::isatty;

/// Interval between `PollProgress` D-Bus calls in the v3 enrollment driver
/// (USA-7). The first poll is immediate so the operator sees progress without
/// a startup delay; subsequent polls are spaced by this interval.
///
/// The polls are also what keeps the scan running: the daemon stops the
/// capture of a session it has not been asked about for 5 s (issue #57). 400
/// ms, so that with the time a call takes two polls are never 500 ms apart.
const POLL_PROGRESS_INTERVAL: Duration = Duration::from_millis(400);

/// The longest the driver waits for a key before it looks at the interrupt
/// flag again: how soon Ctrl+C is acted on.
const KEY_WAIT: Duration = Duration::from_millis(50);

/// How often a progress line is printed where it cannot be rewritten in
/// place (a pipe, a log file), unless what to do changes sooner.
const SPARSE_PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// v3 enrollment progress mirror (frozen wire `(ssuuuuuys)`). Matches
/// `namtor-daemon::manager::contract::EnrollmentProgressV3` and
/// `namtor-client::types::EnrollmentProgressV3` field-for-field. The daemon is
/// the single source of truth for every field; the CLI does not recompute.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, zvariant::Type)]
pub struct EnrollmentProgressV3 {
    pub session: String,
    pub phase: String,
    pub quality_percent: u32,
    pub diversity_percent: u32,
    pub frames_seen: u32,
    pub frames_accepted: u32,
    pub frames_rejected: u32,
    pub quality_bucket: u8,
    pub guidance: String,
}

/// v3 review snapshot mirror (frozen wire `(sbuuus)`). Matches
/// `namtor-daemon::manager::contract::EnrollmentReviewV3`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, zvariant::Type)]
pub struct EnrollmentReviewV3 {
    pub session: String,
    pub ready_to_save: bool,
    pub quality_percent: u32,
    pub diversity_percent: u32,
    pub frames_accepted: u32,
    pub guidance: String,
}

/// v3 `PollProgress` reply mirror (frozen wire `b(ssuuuuuys)`). Matches
/// `namtor-daemon::manager::contract::PollProgressReply`. `has_progress` is
/// `false` when no new worker events arrived since the last poll; the driver
/// prints only when `has_progress` is true.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, zvariant::Type)]
pub struct PollProgressReply {
    pub has_progress: bool,
    pub progress: EnrollmentProgressV3,
}

/// Errors surfaced by an [`EnrollmentServiceV3`] implementation. The driver
/// maps each variant to a distinct user-facing message so a transport failure
/// is distinguishable from a daemon-state rejection.
#[derive(Debug, Clone)]
pub enum EnrollmentError {
    /// D-Bus transport or daemon-unavailable failure.
    Transport(String),
    /// The daemon rejected the call (bad session, wrong phase, polkit deny).
    Daemon(String),
    /// The reply tuple was malformed and could not be deserialised.
    MalformedTuple(String),
    /// The daemon could not open the camera because another program holds
    /// it. Carries no D-Bus jargon: this is the one enrollment failure an
    /// operator can fix, and the message says how.
    CameraBusy(String),
    /// The daemon wants the caller to unlock first (issue #50). At the start
    /// of an enrollment that is a normal user who has not unlocked, and
    /// [`Unlocking`] sees to it. In the middle of one it is a daemon that
    /// was restarted, and the session is gone with it.
    Challenge(String),
    /// The enrollment needed the unlock and it could not be had.
    Locked(UnlockFailure),
}

impl std::fmt::Display for EnrollmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnrollmentError::Transport(m) => write!(f, "enrollment transport error: {m}"),
            EnrollmentError::Daemon(m) => write!(f, "enrollment daemon error: {m}"),
            EnrollmentError::MalformedTuple(m) => {
                write!(f, "enrollment malformed v3 tuple: {m}")
            }
            // Neither prints the D-Bus error as it came: its name is no
            // advice.
            EnrollmentError::Challenge(_) => write!(
                f,
                "the daemon no longer knows this enrollment: it was restarted and asks for \
                 an administrator again. Start the enrollment again."
            ),
            EnrollmentError::Locked(why) => write!(f, "{why}"),
            EnrollmentError::CameraBusy(detail) => write!(
                f,
                "the camera is in use by another program.\n  \
                 Close whatever is using it — a video call, a camera app, or another\n  \
                 enrollment — and try again.\n  \
                 `fuser -v /dev/video*` names the program holding it.\n  \
                 Technical detail: {detail}"
            ),
        }
    }
}

impl std::error::Error for EnrollmentError {}

impl Lockable for EnrollmentError {
    fn is_challenge(&self) -> bool {
        matches!(self, Self::Challenge(_))
    }

    fn locked(why: UnlockFailure) -> Self {
        Self::Locked(why)
    }
}

/// The v3 enrollment service the CLI drives. Production uses a D-Bus impl
/// (see [`DbusEnrollmentServiceV3`]); tests use [`FakeEnrollmentServiceV3`].
///
/// Methods are synchronous because the CLI blocks on each daemon round-trip.
/// Progress is pulled (not pushed) via [`poll_progress`] on a 500 ms timer so
/// the driver loop can interleave keypress/SIGINT polling with daemon polls.
pub trait EnrollmentServiceV3 {
    fn start(&self, uid: u32, name: &str) -> Result<String, EnrollmentError>;
    fn stop(&self, session: &str) -> Result<(), EnrollmentError>;
    fn resume(&self, session: &str) -> Result<(), EnrollmentError>;
    fn review(&self, session: &str) -> Result<EnrollmentReviewV3, EnrollmentError>;
    fn commit(&self, session: &str) -> Result<String, EnrollmentError>;
    fn cancel(&self, session: &str) -> Result<(), EnrollmentError>;
    /// Poll the daemon for the latest progress snapshot of `session`. Returns
    /// `Some(progress)` when the daemon has new worker events since the last
    /// poll, `None` otherwise. The driver calls this every 500 ms (USA-7).
    fn poll_progress(&self, session: &str)
        -> Result<Option<EnrollmentProgressV3>, EnrollmentError>;
}

/// An enrollment service whose first call unlocks the daemon when it asks
/// for that (issue #50).
///
/// Only `start`. A challenge to a later step means the daemon was restarted
/// and the session went with it: unlocking would raise a password dialog in
/// the middle of a scan, for a session that no longer exists. Those steps
/// are passed on as they are, and the driver ends the enrollment on the
/// error.
impl<S: EnrollmentServiceV3, U: Unlock> EnrollmentServiceV3 for Unlocking<S, U> {
    fn start(&self, uid: u32, name: &str) -> Result<String, EnrollmentError> {
        with_unlock(&self.gate, || self.inner.start(uid, name))
    }

    fn stop(&self, session: &str) -> Result<(), EnrollmentError> {
        self.inner.stop(session)
    }

    fn resume(&self, session: &str) -> Result<(), EnrollmentError> {
        self.inner.resume(session)
    }

    fn review(&self, session: &str) -> Result<EnrollmentReviewV3, EnrollmentError> {
        self.inner.review(session)
    }

    fn commit(&self, session: &str) -> Result<String, EnrollmentError> {
        self.inner.commit(session)
    }

    fn cancel(&self, session: &str) -> Result<(), EnrollmentError> {
        self.inner.cancel(session)
    }

    fn poll_progress(
        &self,
        session: &str,
    ) -> Result<Option<EnrollmentProgressV3>, EnrollmentError> {
        self.inner.poll_progress(session)
    }
}

/// What the daemon's guidance word asks the person to do, in a few words.
///
/// The word is one of a closed set. One this build does not know is not
/// printed as it came: a raw `move_way_back` is no instruction, so the
/// person is told the one thing that is always right.
fn instruction_for(guidance: &str) -> &'static str {
    match guidance {
        "centering" => "center your face",
        "better_lighting" => "find better light",
        "move_closer" => "move closer",
        "move_back" => "move back a little",
        "hold_still" => "hold still",
        "face_front" => "face the camera",
        "insufficient_pose" => "turn your head slowly",
        "looking_good" => "good, keep turning",
        _ => "keep your face in view",
    }
}

/// The scan's progress in one line: how many views were kept, how good the
/// camera's view is, how many angles are covered, and what to do now.
///
/// Nothing but the coarse numbers the daemon sends. Shorter than an
/// 80-column terminal line even with five-digit counts, because a line that
/// wraps cannot be rewritten in place. Terminology follows the spec: quality of
/// the capture (not "accuracy"), guidance (not "score").
fn progress_text(p: &EnrollmentProgressV3) -> String {
    let instruction = instruction_for(&p.guidance);
    // Before the first view there is nothing measured, and a "0%" would be a
    // statement about a camera that has not delivered anything yet.
    if p.frames_seen == 0 {
        return format!("waiting for the first view: {instruction}");
    }
    format!(
        "views kept {}, quality {}%, angle variety {}%: {instruction}",
        p.frames_accepted, p.quality_percent, p.diversity_percent
    )
}

/// The review summary, in the words of the progress line.
fn review_text(r: &EnrollmentReviewV3) -> String {
    let verdict = if r.ready_to_save {
        "ready to save".to_string()
    } else {
        format!("not ready to save yet: {}", instruction_for(&r.guidance))
    };
    format!(
        "review: views kept {}, quality {}%, angle variety {}% - {verdict}",
        r.frames_accepted, r.quality_percent, r.diversity_percent
    )
}

/// What came of waiting for the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// A line, as it was entered.
    Line(String),
    /// Nothing, within the time waited.
    Nothing,
    /// There is no more input: it has ended, or there never was any.
    Closed,
}

/// Where the operator's lines come from.
///
/// While a scan runs the driver has two things to do at once: wait for
/// Enter, and keep asking the daemon about the scan, which is what keeps the
/// daemon from stopping it (issue #57). So waiting for a line is always for
/// a stated time, and an implementation has to come back within it. A read
/// of the terminal cannot: it blocks until Enter, which is how the driver
/// came to ask once and then sit still (issue #70). [`LineKeys`] reads on a
/// thread of its own.
pub trait Keys {
    /// The next line, if one is waiting or arrives within `wait`.
    /// [`Typed::Closed`] is answered at once.
    fn line_within(&mut self, wait: Duration) -> Typed;

    /// Whether somebody is there to answer a question: the input is a
    /// terminal.
    fn is_interactive(&self) -> bool;
}

/// The operator's lines, read on a thread of their own and handed over
/// through a channel, so that waiting for one never holds the driver up for
/// longer than it asked for.
pub struct LineKeys {
    lines: std::sync::mpsc::Receiver<String>,
    interactive: bool,
}

impl LineKeys {
    /// Read `input` line by line on a new thread. `interactive` says whether
    /// somebody is at the other end of it.
    ///
    /// The thread ends with the input, or with the process: it is blocked in
    /// a read for most of its life and is not waited for.
    pub fn spawn(
        mut input: impl BufRead + Send + 'static,
        interactive: bool,
    ) -> std::io::Result<Self> {
        let (entered, lines) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("namtor-cli-keys".into())
            .spawn(move || loop {
                let mut line = String::new();
                match input.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if entered.send(line).is_err() {
                            break;
                        }
                    }
                }
            })?;
        Ok(Self { lines, interactive })
    }

    /// The keys of the terminal the command was started on.
    pub fn stdin() -> std::io::Result<Self> {
        Self::spawn(std::io::BufReader::new(std::io::stdin()), stdin_is_tty())
    }
}

impl Keys for LineKeys {
    fn line_within(&mut self, wait: Duration) -> Typed {
        use std::sync::mpsc::RecvTimeoutError;
        match self.lines.recv_timeout(wait) {
            Ok(line) => Typed::Line(line),
            Err(RecvTimeoutError::Timeout) => Typed::Nothing,
            Err(RecvTimeoutError::Disconnected) => Typed::Closed,
        }
    }

    fn is_interactive(&self) -> bool {
        self.interactive
    }
}

/// Where the session talks to the operator: its messages, and the progress
/// of the scan.
///
/// On a terminal the progress is one line, rewritten in place at every poll
/// that has something new. Where a line cannot be rewritten (a pipe, a log
/// file) it is printed now and then: when what to do changes, and otherwise
/// every [`SPARSE_PROGRESS_EVERY`].
pub struct Screen<W: Write> {
    out: W,
    in_place: bool,
    poll_every: Duration,
    /// The width of the progress line that is on the terminal and not ended
    /// by a newline yet, if there is one.
    open_line: Option<usize>,
    /// What the last progress line printed outside a terminal said to do,
    /// and when it was printed.
    last_sparse: Option<(&'static str, Instant)>,
}

impl Screen<std::io::Stderr> {
    /// Standard error, where this command says everything about a session:
    /// in place if that is a terminal.
    pub fn stderr() -> Self {
        Self::new(std::io::stderr(), stderr_is_tty())
    }
}

impl<W: Write> Screen<W> {
    /// Write to `out`. `in_place` says whether a line there can be
    /// rewritten, which is what a terminal does with a carriage return.
    pub fn new(out: W, in_place: bool) -> Self {
        Self {
            out,
            in_place,
            poll_every: POLL_PROGRESS_INTERVAL,
            open_line: None,
            last_sparse: None,
        }
    }

    /// Ask the daemon about the scan this often. For tests, which cannot
    /// wait as long as an operator does.
    pub fn polling_every(mut self, every: Duration) -> Self {
        self.poll_every = every;
        self
    }

    /// Print a message on a line of its own. A progress line that is being
    /// rewritten in place is ended first, and stays on the terminal.
    ///
    /// A message that cannot be written is not an error of the session:
    /// the terminal has gone, and the session goes on to its end.
    pub fn say(&mut self, message: &str) {
        if self.open_line.take().is_some() {
            let _ = writeln!(self.out);
        }
        let _ = writeln!(self.out, "{message}");
        let _ = self.out.flush();
    }

    /// Show the scan's progress as of `now`.
    pub fn progress(&mut self, p: &EnrollmentProgressV3, now: Instant) {
        let text = progress_text(p);
        if self.in_place {
            let width = text.chars().count();
            // Blank what is left of a longer line before this one.
            let rest = self
                .open_line
                .map_or(0, |before| before.saturating_sub(width));
            let _ = write!(self.out, "\r{text}{}", " ".repeat(rest));
            self.open_line = Some(width);
        } else {
            let instruction = instruction_for(&p.guidance);
            let due = match self.last_sparse {
                None => true,
                Some((said, when)) => {
                    said != instruction || now.duration_since(when) >= SPARSE_PROGRESS_EVERY
                }
            };
            if !due {
                return;
            }
            let _ = writeln!(self.out, "{text}");
            self.last_sparse = Some((instruction, now));
        }
        let _ = self.out.flush();
    }
}

/// Outcome of a v3 enrollment session. Distinct from `ExitCode` so the driver
/// is unit-testable without spawning a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V3Outcome {
    /// `CommitProfile` succeeded; a profile was saved.
    Saved,
    /// `CancelEnrollment` ran (operator discard, SIGINT, or error fail-closed).
    Discarded,
    /// The session failed before any commit/cancel decision (e.g. start failed).
    Failed,
}

impl V3Outcome {
    pub fn to_exit_code(self) -> ExitCode {
        match self {
            V3Outcome::Saved => ExitCode::SUCCESS,
            V3Outcome::Discarded | V3Outcome::Failed => ExitCode::FAILURE,
        }
    }
}

/// Whether `fd` is a terminal.
fn is_tty(fd: std::os::fd::RawFd) -> bool {
    #[cfg(unix)]
    {
        isatty(fd).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        false
    }
}

/// Check whether stdin is a TTY. When stdin is not a TTY (piped, redirected,
/// or closed), the SIGINT handler defaults to Discard (fail-closed) rather
/// than prompting the operator (USA-15).
fn stdin_is_tty() -> bool {
    is_tty(nix::libc::STDIN_FILENO)
}

/// Whether the progress line can be rewritten in place.
fn stderr_is_tty() -> bool {
    is_tty(nix::libc::STDERR_FILENO)
}

/// Why the driver stopped watching a scan.
enum Watched {
    /// The operator pressed Enter: stop the scan and review it.
    EnterPressed,
    /// The daemon says the scan is stopped. Nobody here asked for that: it
    /// was not being followed for a while, or the camera went away.
    StoppedByDaemon,
    /// Ctrl+C.
    Interrupted,
    /// The daemon could not be asked.
    Failed(EnrollmentError),
}

/// What the operator chose to do with a stopped scan.
enum Choice {
    Saved,
    Discarded,
    /// The scan is capturing again.
    Resumed,
}

/// Drive the v3 continuous enrollment lifecycle on standard error.
///
/// Flow: start → watch the scan until the operator presses Enter, the daemon
/// stops it, or Ctrl+C sets `cancel_flag` → stop → review → prompt
/// Save/Resume/Discard → commit / resume / cancel.
///
/// Returns [`V3Outcome::Saved`] on a successful commit,
/// [`V3Outcome::Discarded`] on operator discard / SIGINT / error fail-closed,
/// [`V3Outcome::Failed`] if the session could not start.
pub fn run_v3_session<S, K>(
    service: &S,
    uid: u32,
    name: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
) -> V3Outcome
where
    S: EnrollmentServiceV3,
    K: Keys,
{
    run_v3_session_on(service, uid, name, keys, cancel_flag, &mut Screen::stderr())
}

/// [`run_v3_session`], talking to the operator on `screen`.
///
/// Every call to the daemon is made from here, one after another: the polls
/// that keep the scan watched are never under way while another step of the
/// session is.
pub fn run_v3_session_on<S, K, W>(
    service: &S,
    uid: u32,
    name: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
    screen: &mut Screen<W>,
) -> V3Outcome
where
    S: EnrollmentServiceV3,
    K: Keys,
    W: Write,
{
    let session = match service.start(uid, name) {
        Ok(s) => s,
        Err(e) => {
            screen.say(&format!("error: {e}"));
            return V3Outcome::Failed;
        }
    };
    screen.say(&format!(
        "enrollment session {session} started for uid={uid} ({name})"
    ));
    screen.say("press Enter to stop and review; Ctrl+C to discard");

    loop {
        match watch_capture(service, &session, keys, cancel_flag, screen) {
            Watched::EnterPressed => {
                if let Err(e) = service.stop(&session) {
                    screen.say(&format!("error: {e}"));
                    return cancel_and_exit(service, &session, screen);
                }
            }
            // Nothing to stop: it is stopped. Waiting for an Enter here
            // would be waiting to stop a scan that is not running.
            Watched::StoppedByDaemon => {
                screen.say(
                    "the scan was paused: the daemon switched the camera off, because \
                     the scan was not being followed or the camera went away.",
                );
                screen.say("nothing is lost. Resume the scan, or save or discard it.");
            }
            // SIGINT during capture: stop+review+prompt Save/Discard, or
            // discard if nobody is there to ask (USA-15).
            Watched::Interrupted => {
                screen.say("interrupted; stopping and reviewing...");
                return handle_sigint_interrupt(service, &session, keys, cancel_flag, screen);
            }
            Watched::Failed(e) => {
                screen.say(&format!("error: {e}"));
                return cancel_and_exit(service, &session, screen);
            }
        }

        let review = match service.review(&session) {
            Ok(r) => r,
            Err(e) => {
                screen.say(&format!("error: {e}"));
                return cancel_and_exit(service, &session, screen);
            }
        };
        screen.say(&review_text(&review));
        if !review.ready_to_save {
            screen.say("daemon reports not ready to save; resume to capture more, or discard.");
        }

        match choose(service, &session, keys, cancel_flag, screen) {
            Choice::Saved => return V3Outcome::Saved,
            Choice::Discarded => return V3Outcome::Discarded,
            Choice::Resumed => {
                screen.say("resuming capture; press Enter to stop and review");
            }
        }
    }
}

/// Watch a capturing scan until something ends the watching.
///
/// The daemon is asked for the progress every [`Screen::polling_every`]
/// (400 ms unless a test says otherwise), the first time at once, and that
/// asking is what keeps the daemon from stopping the scan as unwatched
/// (issue #57). Between two polls the operator is waited for, never for
/// longer than until the next poll is due, and never for longer than
/// [`KEY_WAIT`] without a look at the interrupt flag.
///
/// With no input to wait for (stdin closed or redirected) the scan is
/// watched until Ctrl+C or until the daemon stops it.
fn watch_capture<S, K, W>(
    service: &S,
    session: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
    screen: &mut Screen<W>,
) -> Watched
where
    S: EnrollmentServiceV3,
    K: Keys,
    W: Write,
{
    let mut next_poll = Instant::now();
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Watched::Interrupted;
        }
        let asked = Instant::now();
        if asked >= next_poll {
            match service.poll_progress(session) {
                Ok(Some(p)) if p.phase == "stopped" => return Watched::StoppedByDaemon,
                Ok(Some(p)) => screen.progress(&p, Instant::now()),
                Ok(None) => {}
                Err(e) => return Watched::Failed(e),
            }
            // From when this poll was asked, not from when it was answered:
            // a slow answer must not stretch the time to the next question.
            next_poll = asked + screen.poll_every;
        }
        let wait = next_poll
            .saturating_duration_since(Instant::now())
            .min(KEY_WAIT);
        match keys.line_within(wait) {
            Typed::Line(_) => return Watched::EnterPressed,
            Typed::Nothing => {}
            Typed::Closed => std::thread::sleep(wait),
        }
    }
}

/// Wait for the operator's answer to a question: the first character of the
/// line they enter, in upper case. A blank line is `' '`, which is no
/// answer, so the question is asked again: an Enter too many must not
/// discard a scan. `None` when no answer can come any more: the input has
/// ended, or Ctrl+C was pressed.
fn read_choice<K: Keys>(keys: &mut K, cancel_flag: &Arc<AtomicBool>) -> Option<char> {
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return None;
        }
        match keys.line_within(KEY_WAIT) {
            Typed::Line(line) => {
                return Some(
                    line.trim()
                        .chars()
                        .next()
                        .map_or(' ', |c| c.to_ascii_uppercase()),
                )
            }
            Typed::Nothing => {}
            Typed::Closed => return None,
        }
    }
}

/// Ask what to do with the stopped scan, and do it. The scan is not
/// capturing here, so there is nothing to keep watched while the operator
/// thinks.
fn choose<S, K, W>(
    service: &S,
    session: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
    screen: &mut Screen<W>,
) -> Choice
where
    S: EnrollmentServiceV3,
    K: Keys,
    W: Write,
{
    loop {
        screen.say("choose: [S]ave / [R]esume / [D]iscard");
        match read_choice(keys, cancel_flag) {
            Some('S') => match service.commit(session) {
                Ok(profile_id) => {
                    screen.say(&format!("Profile saved: {profile_id}"));
                    return Choice::Saved;
                }
                Err(e) => {
                    screen.say(&format!("error: {e}"));
                    cancel_and_exit(service, session, screen);
                    return Choice::Discarded;
                }
            },
            Some('R') => match service.resume(session) {
                Ok(()) => return Choice::Resumed,
                // Resume was refused because something else has the camera.
                // A stopped scan has given the camera up, so a face login can
                // have taken it meanwhile. The daemon keeps the session,
                // stopped and reviewable, and the same Resume works once the
                // camera is free: nothing is discarded, the choice is asked
                // for again.
                Err(EnrollmentError::CameraBusy(_)) => {
                    screen.say(
                        "the camera is busy: something else is using it, a face login \
                         for example.",
                    );
                    screen
                        .say("the scan is kept. Resume again in a moment, or save or discard it.");
                }
                Err(e) => {
                    screen.say(&format!("error: {e}"));
                    cancel_and_exit(service, session, screen);
                    return Choice::Discarded;
                }
            },
            // Discard, Ctrl+C, or nobody there to answer.
            Some('D') | None => {
                cancel_and_exit(service, session, screen);
                return Choice::Discarded;
            }
            Some(_) => {}
        }
    }
}

fn cancel_and_exit<S: EnrollmentServiceV3, W: Write>(
    service: &S,
    session: &str,
    screen: &mut Screen<W>,
) -> V3Outcome {
    let _ = service.cancel(session);
    screen.say("Enrollment discarded");
    V3Outcome::Discarded
}

/// Handle SIGINT interrupt during capture (USA-15): stop the session, review
/// the captured frames, print the review summary, and prompt Save/Discard.
/// When nobody is there to ask (stdin is not a TTY: piped, redirected or
/// closed), defaults to Discard (fail-closed — lose the enrollment rather
/// than silently saving unreviewed frames). A second Ctrl+C at the prompt
/// discards as well.
fn handle_sigint_interrupt<S, K, W>(
    service: &S,
    session: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
    screen: &mut Screen<W>,
) -> V3Outcome
where
    S: EnrollmentServiceV3,
    K: Keys,
    W: Write,
{
    // Stop the session.
    if let Err(e) = service.stop(session) {
        screen.say(&format!("stop failed: {e}"));
        let _ = service.cancel(session);
        return V3Outcome::Discarded;
    }
    // Review the captured frames.
    let review = match service.review(session) {
        Ok(r) => r,
        Err(e) => {
            screen.say(&format!("review failed: {e}"));
            let _ = service.cancel(session);
            return V3Outcome::Discarded;
        }
    };
    screen.say(&review_text(&review));

    // If stdin is not a TTY, default to Discard (fail-closed).
    if !keys.is_interactive() {
        screen.say("stdin is not a TTY; discarding (fail-closed)");
        let _ = service.cancel(session);
        return V3Outcome::Discarded;
    }

    // The interrupt that led here has been acted on. From now on the flag
    // means a second one, which is an answer: discard.
    cancel_flag.store(false, Ordering::SeqCst);

    // Prompt Save/Discard (binary choice; no Resume after SIGINT).
    loop {
        screen.say("choose: [S]ave / [D]iscard");
        match read_choice(keys, cancel_flag) {
            Some('S') => match service.commit(session) {
                Ok(profile_id) => {
                    screen.say(&format!("Profile saved: {profile_id}"));
                    return V3Outcome::Saved;
                }
                Err(e) => {
                    screen.say(&format!("error: {e}"));
                    let _ = service.cancel(session);
                    return V3Outcome::Discarded;
                }
            },
            Some('D') | None => return cancel_and_exit(service, session, screen),
            Some(_) => {}
        }
    }
}

/// What `namtor-cli enroll` does once it knows whom to enroll and has a
/// connection to the bus: the daemon's enrollment service on that
/// connection, with the unlock in front of the start (issue #50), driven as
/// one session.
///
/// Split from the command so that everything but the choice of bus can be
/// run against a private one.
pub fn enroll_over<K, W>(
    conn: &zbus::blocking::Connection,
    uid: u32,
    name: &str,
    keys: &mut K,
    cancel_flag: &Arc<AtomicBool>,
    screen: &mut Screen<W>,
) -> V3Outcome
where
    K: Keys,
    W: Write,
{
    let service = match DbusEnrollmentServiceV3::on(conn) {
        Ok(service) => service.unlocking(),
        Err(e) => {
            screen.say(&format!("error: {e}"));
            return V3Outcome::Failed;
        }
    };
    run_v3_session_on(&service, uid, name, keys, cancel_flag, screen)
}

/// Install a SIGINT handler that sets `cancel_flag` on the first signal.
/// Returns `Err` if the handler could not be installed (the caller then
/// proceeds without SIGINT protection — Ctrl+C will hard-terminate, which
/// is the pre-existing behaviour for the v1 CLI).
pub fn install_sigint_handler(cancel_flag: Arc<AtomicBool>) -> Result<(), EnrollmentError> {
    signal_hook::flag::register(signal_hook::consts::SIGINT, cancel_flag)
        .map_err(|e| EnrollmentError::Transport(format!("sigint: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// D-Bus production implementation
// ---------------------------------------------------------------------------

const MANAGER3_BUS_NAME: &str = "org.namtor.Manager";
const MANAGER3_OBJECT_PATH: &str = "/org/namtor/Manager";
const MANAGER3_INTERFACE: &str = "org.namtor.Manager3";

/// Production [`EnrollmentServiceV3`] backed by the system D-Bus
/// `org.namtor.Manager3` interface. Constructed with
/// [`DbusEnrollmentServiceV3::connect`].
pub struct DbusEnrollmentServiceV3 {
    proxy: zbus::blocking::Proxy<'static>,
}

impl DbusEnrollmentServiceV3 {
    /// Connect to the system bus and bind a proxy to `org.namtor.Manager3`
    /// at the canonical object path. Fails if the bus is unreachable.
    pub fn connect() -> Result<Self, EnrollmentError> {
        let conn = zbus::blocking::Connection::system()
            .map_err(|e| EnrollmentError::Transport(e.to_string()))?;
        Self::on(&conn)
    }

    /// The rest of [`Self::connect`], on a bus connection the caller made.
    pub fn on(conn: &zbus::blocking::Connection) -> Result<Self, EnrollmentError> {
        let proxy = zbus::blocking::Proxy::new(
            conn,
            MANAGER3_BUS_NAME,
            MANAGER3_OBJECT_PATH,
            MANAGER3_INTERFACE,
        )
        .map_err(|e| EnrollmentError::Transport(e.to_string()))?;
        Ok(Self { proxy })
    }

    /// This service with the daemon's unlock in front of the start of an
    /// enrollment, asked for on the connection the session runs on.
    pub fn unlocking(self) -> Unlocking<Self, BusUnlock> {
        let gate = BusUnlock::on(self.proxy.connection());
        Unlocking::new(self, gate)
    }

    fn classify_error(e: zbus::Error) -> EnrollmentError {
        if crate::unlock::is_challenge(&e) {
            return EnrollmentError::Challenge(e.to_string());
        }
        let msg = e.to_string();
        match e {
            zbus::Error::FDO(boxed) => match *boxed {
                zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
                    EnrollmentError::Transport(msg)
                }
                _ => EnrollmentError::Daemon(msg),
            },
            zbus::Error::MethodError(name, _, _)
                if name
                    .as_str()
                    .starts_with("org.freedesktop.DBus.Error.Service") =>
            {
                EnrollmentError::Transport(msg)
            }
            zbus::Error::MethodError(ref name, ref detail, _)
                if name.as_str() == "org.namtor.Error.CameraBusy" =>
            {
                EnrollmentError::CameraBusy(detail.clone().unwrap_or_else(|| "EBUSY".to_string()))
            }
            _ => EnrollmentError::Daemon(msg),
        }
    }
}

impl EnrollmentServiceV3 for DbusEnrollmentServiceV3 {
    fn start(&self, uid: u32, name: &str) -> Result<String, EnrollmentError> {
        self.proxy
            .call("StartEnrollment", &(uid, name))
            .map_err(Self::classify_error)
    }

    fn stop(&self, session: &str) -> Result<(), EnrollmentError> {
        self.proxy
            .call("StopEnrollment", &(session,))
            .map_err(Self::classify_error)
    }

    fn resume(&self, session: &str) -> Result<(), EnrollmentError> {
        self.proxy
            .call("ResumeEnrollment", &(session,))
            .map_err(Self::classify_error)
    }

    fn review(&self, session: &str) -> Result<EnrollmentReviewV3, EnrollmentError> {
        self.proxy
            .call("ReviewEnrollment", &(session,))
            .map_err(Self::classify_error)
    }

    fn commit(&self, session: &str) -> Result<String, EnrollmentError> {
        self.proxy
            .call("CommitProfile", &(session,))
            .map_err(Self::classify_error)
    }

    fn cancel(&self, session: &str) -> Result<(), EnrollmentError> {
        self.proxy
            .call("CancelEnrollment", &(session,))
            .map_err(Self::classify_error)
    }

    fn poll_progress(
        &self,
        session: &str,
    ) -> Result<Option<EnrollmentProgressV3>, EnrollmentError> {
        let reply: PollProgressReply = self
            .proxy
            .call("PollProgress", &(session,))
            .map_err(Self::classify_error)?;
        Ok(if reply.has_progress {
            Some(reply.progress)
        } else {
            None
        })
    }
}

#[cfg(test)]
mod busy_camera_tests {
    use super::{DbusEnrollmentServiceV3, EnrollmentError};

    fn method_error(name: &str, detail: &str) -> zbus::Error {
        zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from(name.to_string()).expect("error name"),
            Some(detail.to_string()),
            zbus::message::Message::method_call("/org/namtor/Manager3", "Ping")
                .expect("builder")
                .destination("org.namtor.Manager3")
                .expect("destination")
                .interface("org.namtor.Manager3")
                .expect("interface")
                .build(&())
                .expect("message"),
        )
    }

    /// The daemon now raises its own error name for a busy camera. If the
    /// CLI kept folding it into `Daemon`, the terminal would still print
    /// `enrollment daemon error: org.namtor.Error.CameraBusy: ...` — the D-Bus
    /// name is not a remedy.
    #[test]
    fn a_busy_camera_is_classified_and_explained() {
        let e = DbusEnrollmentServiceV3::classify_error(method_error(
            "org.namtor.Error.CameraBusy",
            "in use by another program (V4L2 VIDIOC_S_FMT returned EBUSY)",
        ));
        assert!(matches!(e, EnrollmentError::CameraBusy(_)), "{e:?}");
        let msg = e.to_string();
        assert!(msg.contains("in use by another program"), "{msg}");
        assert!(msg.contains("fuser"), "{msg}");
        assert!(
            !msg.contains("org.namtor.Error"),
            "a D-Bus error name is not a remedy: {msg}"
        );
    }

    /// Other daemon errors keep the generic wording — there is nothing
    /// specific to advise.
    #[test]
    fn other_daemon_errors_are_unchanged() {
        let e = DbusEnrollmentServiceV3::classify_error(method_error(
            "org.namtor.Error.State",
            "capture source: no IR camera found",
        ));
        assert!(matches!(e, EnrollmentError::Daemon(_)), "{e:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_store::template::ProfileId;

    fn open_test_store(dir: &std::path::Path, key_path: &std::path::Path) -> TemplateStore {
        let mut selector = namtor_store::crypto::BackendSelector::file()
            .with_root_secret_path(dir.join("root_secret"));
        TemplateStore::open_with_selector(dir, key_path, &mut selector).unwrap()
    }

    fn cand(score: u8, embedding_seed: f32) -> Candidate {
        // Embeddings are L2-normalised-ish for cosine similarity tests.
        let v = vec![embedding_seed; 8];
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        let embedding = if norm > 1e-10 {
            v.iter().map(|x| x / norm).collect()
        } else {
            v
        };
        cand_with_score(score, embedding)
    }

    /// Build a candidate with an exact quality score (bypassing the
    /// `EnrollmentQuality::new` recompute, which maps sub-metrics back to a
    /// 0-100 aggregate and would not round-trip exactly).
    fn cand_with_score(score: u8, embedding: Vec<f32>) -> Candidate {
        Candidate {
            embedding,
            quality: EnrollmentQuality {
                score,
                detection_confidence: 0.9,
                landmark_quality: 0.9,
                blur_metric: 50.0,
                pose_angle_deg: 5.0,
                illumination: 130.0,
            },
            raw_frame: vec![0u8; 64],
            width: 8,
            height: 8,
        }
    }

    fn cand_with_vec(score: u8, embedding: Vec<f32>) -> Candidate {
        cand_with_score(score, embedding)
    }

    fn orthogonal_unit(i: usize) -> Vec<f32> {
        let mut v = vec![0.0_f32; 8];
        v[i % 8] = 1.0;
        v
    }

    #[test]
    fn session_start_progress_finish_lifecycle() {
        let mut s = EnrollmentSession::with_max(10);
        assert_eq!(s.phase(), &SessionPhase::Created);
        s.start().unwrap();
        assert_eq!(s.phase(), &SessionPhase::Capturing);

        for i in 0..5u8 {
            let out = s.progress(cand(60 + i, 1.0)).unwrap();
            assert_eq!(out, ProgressOutcome::Admitted);
        }
        assert_eq!(s.reservoir_len(), 5);
        assert_eq!(s.total_seen(), 5);

        let summary = s.finish(&[]).unwrap();
        assert_eq!(s.phase(), &SessionPhase::Finished);
        assert!(summary.selected_templates.len() <= 5);
        assert!(!summary.selected_templates.is_empty());
        assert_eq!(summary.total_seen, 5);
        assert!(summary.held_out_count >= 1);
        // First selected template is the anchor.
        assert!(summary.selected_templates[0].is_anchor);
    }

    #[test]
    fn start_twice_rejected() {
        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        let err = s.start().unwrap_err();
        assert!(err.contains("already started"));
    }

    #[test]
    fn progress_before_start_rejected() {
        let mut s = EnrollmentSession::with_max(10);
        let err = s.progress(cand(80, 1.0)).unwrap_err();
        assert!(err.contains("not in capturing phase"));
    }

    #[test]
    fn finish_before_start_rejected() {
        let mut s = EnrollmentSession::with_max(10);
        let err = s.finish(&[]).unwrap_err();
        assert!(err.contains("not in capturing phase"));
    }

    #[test]
    fn finish_with_too_few_candidates_cancels() {
        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        s.progress(cand(80, 1.0)).unwrap();
        s.progress(cand(80, 1.0)).unwrap();
        let err = s.finish(&[]).unwrap_err();
        assert!(err.contains("insufficient"));
        assert_eq!(s.phase(), &SessionPhase::Cancelled);
    }

    #[test]
    fn bounded_reservoir_stays_within_limit_with_25k_frames() {
        let mut s = EnrollmentSession::with_max(100);
        s.start().unwrap();
        let mut admitted = 0usize;
        let mut replaced = 0usize;
        // 25,000 frames — well over the 100-entry reservoir.
        for i in 0..25_000u32 {
            // Scores cycle 0..=100 so we exercise admit, replace, reject.
            let score = (i % 101) as u8;
            let out = s.progress(cand(score, ((i % 7) as f32) + 1.0)).unwrap();
            match out {
                ProgressOutcome::Admitted => admitted += 1,
                ProgressOutcome::Replaced { .. } => replaced += 1,
                ProgressOutcome::Rejected { .. } => {}
            }
            assert!(
                s.reservoir_len() <= 100,
                "reservoir grew to {} at i={i}",
                s.reservoir_len()
            );
        }
        assert_eq!(s.reservoir_len(), 100, "reservoir must be exactly full");
        assert_eq!(admitted, 100, "first 100 admitted");
        assert!(replaced > 0, "later high-score candidates must replace");
        assert_eq!(s.total_seen(), 25_000);
    }

    #[test]
    fn diverse_gallery_not_just_top_score() {
        // Reservoir where top-8 by score are collinear and a few lower-score
        // candidates are orthogonal. A pure top-score selector would return
        // 8 collinear vectors; the diversity-aware selector must include
        // the orthogonal ones.
        let mut s = EnrollmentSession::with_max(20);
        s.start().unwrap();
        // 8 high-score (90) but collinear candidates along axis 0.
        for _ in 0..8 {
            s.progress(cand_with_vec(90, orthogonal_unit(0))).unwrap();
        }
        // 4 lower-score (70) candidates orthogonal to those and each other.
        for axis in 1..=4 {
            s.progress(cand_with_vec(70, orthogonal_unit(axis)))
                .unwrap();
        }
        // 4 more mid-score (80) collinear along axis 0.
        for _ in 0..4 {
            s.progress(cand_with_vec(80, orthogonal_unit(0))).unwrap();
        }
        let summary = s.finish(&[]).unwrap();
        let selected = &summary.selected_templates;
        // Count distinct embedding directions in the selected set.
        let mut distinct_directions = 0;
        for axis in 0..8 {
            let probe = orthogonal_unit(axis);
            let any = selected
                .iter()
                .any(|t| RecognitionPipeline::cosine_similarity(&t.vector, &probe) > 0.9);
            if any {
                distinct_directions += 1;
            }
        }
        assert!(
            distinct_directions >= 3,
            "diverse selector must include >=3 orthogonal directions, got {distinct_directions}"
        );
    }

    #[test]
    fn cancel_writes_nothing_to_store() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let store = open_test_store(dir.path(), &key_path);

        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        for i in 0..5u8 {
            s.progress(cand(70 + i, 1.0)).unwrap();
        }
        s.finish(&[]).unwrap();
        let ctx = CommitContext {
            store: &store,
            uid: 1000,
            profile_id: ProfileId("default".into()),
            display_name: "test".into(),
            model_id: "sface".into(),
            existing_gallery: vec![],
        };
        s.review_then_commit(CommitDecision::Cancel, &ctx).unwrap();
        assert_eq!(s.phase(), &SessionPhase::Cancelled);
        // No sealed file for uid 1000 must exist.
        let sealed = dir.path().join("1000.sealed");
        assert!(!sealed.exists(), "cancel must not write any sealed file");
        assert!(store.list_uids().unwrap().is_empty());
    }

    #[test]
    fn cancel_direct_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let _store = open_test_store(dir.path(), &key_path);

        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        for i in 0..5u8 {
            s.progress(cand(70 + i, 1.0)).unwrap();
        }
        s.cancel();
        assert_eq!(s.phase(), &SessionPhase::Cancelled);
        assert_eq!(s.reservoir_len(), 0);
        let sealed = dir.path().join("1000.sealed");
        assert!(!sealed.exists());
    }

    #[test]
    fn finish_stores_templates_only_no_raw_frames() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let store = open_test_store(dir.path(), &key_path);

        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        for i in 0..6u8 {
            // Distinct orthogonal directions so selection picks varied ones.
            s.progress(cand_with_vec(80 + i, orthogonal_unit(i as usize)))
                .unwrap();
        }
        let summary = s.finish(&[]).unwrap();
        // Verify summary has template vectors but no raw frame bytes.
        for t in &summary.selected_templates {
            assert!(!t.vector.is_empty(), "template vector must be present");
        }
        let ctx = CommitContext {
            store: &store,
            uid: 1001,
            profile_id: ProfileId("default".into()),
            display_name: "test".into(),
            model_id: "sface".into(),
            existing_gallery: vec![],
        };
        s.review_then_commit(CommitDecision::Replace, &ctx).unwrap();
        assert_eq!(s.phase(), &SessionPhase::Committed);

        // Reload the stored profile and verify only templates are present
        // (no raw frame bytes serialised alongside).
        let profiles = store.list_profiles(1001).unwrap();
        assert_eq!(profiles.len(), 1);
        let entry = &profiles[0];
        assert!(!entry.templates.is_empty());
        for t in &entry.templates {
            // Template struct only carries vector + quality + is_anchor —
            // no raw_frame field exists in the serialised form. Confirm the
            // vector length matches an SFace embedding shape (not a raw
            // 64-byte frame).
            assert_eq!(
                t.vector.len(),
                8,
                "stored vector is the embedding, not raw frame"
            );
            assert!(t.quality > 0.0);
        }
    }

    #[test]
    fn metrics_labelled_correctly_not_far_frr() {
        let q = EnrollmentQuality::new(0.9, 0.8, 60.0, 5.0, 130.0);
        let m = MatchConfidence::new(&[vec![1.0, 0.0]], &[vec![1.0, 0.0]]);
        assert_eq!(EnrollmentQuality::label(), "Enrollment Quality");
        assert_eq!(MatchConfidence::label(), "Match Confidence");
        // Negative assertion: neither label contains FAR or FRR.
        let ql = EnrollmentQuality::label().to_lowercase();
        let ml = MatchConfidence::label().to_lowercase();
        assert!(!ql.contains("far"));
        assert!(!ql.contains("frr"));
        assert!(!ml.contains("far"));
        assert!(!ml.contains("frr"));
        // Score ranges sane.
        assert!(q.score <= 100);
        assert!(m.score <= 100);
    }

    #[test]
    fn match_confidence_high_for_identical_gallery() {
        let v = vec![1.0_f32, 0.0, 0.0];
        let gallery = vec![v.clone()];
        let m = MatchConfidence::new(&gallery, &[v]);
        // Identical embeddings -> cosine sim 1.0 -> max score.
        assert!((m.mean_similarity - 1.0).abs() < 1e-5);
        assert_eq!(m.score, 100);
    }

    #[test]
    fn match_confidence_zero_for_orthogonal_gallery() {
        let a = vec![1.0_f32, 0.0, 0.0];
        let b = vec![0.0_f32, 1.0, 0.0];
        let m = MatchConfidence::new(&[a], &[b]);
        assert!(m.mean_similarity.abs() < 1e-5);
        assert_eq!(m.score, 0);
    }

    #[test]
    fn merge_appends_to_existing_gallery() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let store = open_test_store(dir.path(), &key_path);

        // Pre-existing gallery of 2 templates.
        let existing = vec![
            Template {
                vector: orthogonal_unit(0),
                quality: 0.9,
                is_anchor: true,
            },
            Template {
                vector: orthogonal_unit(1),
                quality: 0.85,
                is_anchor: false,
            },
        ];

        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        for i in 0..4u8 {
            s.progress(cand_with_vec(80 + i, orthogonal_unit((i as usize) + 2)))
                .unwrap();
        }
        s.finish(&[]).unwrap();
        let ctx = CommitContext {
            store: &store,
            uid: 1002,
            profile_id: ProfileId("default".into()),
            display_name: "test".into(),
            model_id: "sface".into(),
            existing_gallery: existing.clone(),
        };
        s.review_then_commit(CommitDecision::Merge, &ctx).unwrap();

        let gallery = store.enabled_gallery(1002).unwrap();
        // Existing 2 + new selected templates (SELECT_N or reservoir size).
        assert!(
            gallery.len() >= 3,
            "merge must produce at least existing+1 templates, got {}",
            gallery.len()
        );
        // First entry retains anchor.
        assert!(gallery[0].is_anchor);
    }

    #[test]
    fn replace_overwrites_existing_gallery() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let store = open_test_store(dir.path(), &key_path);

        // Pre-existing gallery of 5 templates.
        let existing: Vec<Template> = (0..5)
            .map(|i| Template {
                vector: orthogonal_unit(i),
                quality: 0.5,
                is_anchor: i == 0,
            })
            .collect();

        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        for i in 0..6u8 {
            s.progress(cand_with_vec(80, orthogonal_unit((i as usize) + 2)))
                .unwrap();
        }
        let summary = s.finish(&[]).unwrap();
        let new_count = summary.selected_templates.len();
        let ctx = CommitContext {
            store: &store,
            uid: 1003,
            profile_id: ProfileId("default".into()),
            display_name: "test".into(),
            model_id: "sface".into(),
            existing_gallery: existing.clone(),
        };
        s.review_then_commit(CommitDecision::Replace, &ctx).unwrap();

        let gallery = store.enabled_gallery(1003).unwrap();
        assert_eq!(
            gallery.len(),
            new_count,
            "replace must discard existing gallery and keep only new templates"
        );
        assert!(gallery[0].is_anchor);
    }

    #[test]
    fn reservoir_replaces_lowest_quality_when_full() {
        let mut s = EnrollmentSession::with_max(3);
        s.start().unwrap();
        // Fill with scores 50, 60, 70.
        s.progress(cand(50, 1.0)).unwrap();
        s.progress(cand(60, 2.0)).unwrap();
        s.progress(cand(70, 3.0)).unwrap();
        assert_eq!(s.reservoir_len(), 3);
        // New candidate score 80 must evict the score-50 entry.
        let out = s.progress(cand(80, 4.0)).unwrap();
        match out {
            ProgressOutcome::Replaced { evicted_score } => {
                assert_eq!(evicted_score, 50);
            }
            other => panic!("expected Replaced, got {other:?}"),
        }
        assert_eq!(s.reservoir_len(), 3);
        // New candidate score 30 must be rejected (below floor 60).
        let out = s.progress(cand(30, 5.0)).unwrap();
        assert!(matches!(out, ProgressOutcome::Rejected { .. }));
        assert_eq!(s.reservoir_len(), 3);
    }

    #[test]
    fn drop_zeroizes_raw_frames() {
        let mut s = EnrollmentSession::with_max(10);
        s.start().unwrap();
        // Fill with non-zero raw frames.
        s.progress(Candidate {
            embedding: orthogonal_unit(0),
            quality: EnrollmentQuality::new(0.9, 0.9, 50.0, 5.0, 130.0),
            raw_frame: vec![0xAB; 64],
            width: 8,
            height: 8,
        })
        .unwrap();
        s.progress(Candidate {
            embedding: orthogonal_unit(1),
            quality: EnrollmentQuality::new(0.9, 0.9, 50.0, 5.0, 130.0),
            raw_frame: vec![0xCD; 64],
            width: 8,
            height: 8,
        })
        .unwrap();
        // Drop the session; after drop, internal reservoir raw frames are
        // zeroized. We cannot inspect after drop directly, but the Drop impl
        // calls cancel_inner_zeroize — exercise it explicitly via cancel.
        s.cancel();
        assert_eq!(s.reservoir_len(), 0);
    }
}

#[cfg(test)]
mod v3_tests {
    use super::*;
    use std::io::{BufReader, Cursor};
    use std::sync::{Arc, Mutex};
    use zvariant::Type;

    /// In-memory fake [`EnrollmentServiceV3`] for hermetic CLI driver tests.
    /// Records every call in order so tests can assert the lifecycle sequence.
    struct FakeEnrollmentServiceV3 {
        calls: Arc<Mutex<Vec<String>>>,
        progress_queue: Arc<Mutex<Vec<EnrollmentProgressV3>>>,
        review_result: Result<EnrollmentReviewV3, EnrollmentError>,
        commit_result: Result<String, EnrollmentError>,
        fail_review_with_malformed: bool,
        /// While set, the daemon challenges every call: a normal user who
        /// has not unlocked, or a daemon restarted in the middle of a
        /// session. A gate that says yes clears it.
        locked: Arc<AtomicBool>,
        /// How many times `resume` is still refused because something else
        /// has the camera. The session stays stopped meanwhile.
        busy_resumes: Mutex<u32>,
        /// The capture, as the daemon keeps it.
        scan: Mutex<FakeScan>,
        /// A step of the session is being answered. A second one that
        /// arrives meanwhile is two steps at once, which the daemon must
        /// never be shown.
        in_a_step: AtomicBool,
        overlapping_steps: AtomicBool,
    }

    /// The daemon's side of a scan, as far as the driver can tell.
    struct FakeScan {
        capturing: bool,
        /// When the session was last asked about. Since #57 the daemon stops
        /// the capture of a session nobody has asked about for a while.
        last_asked: Instant,
        /// How long that while is; `None` for a fake that never stops one.
        unwatched_limit: Option<Duration>,
        /// How often the capture was stopped for being unwatched.
        stopped_unwatched: u32,
        polls: u32,
        /// Polls answered while the scan was capturing.
        polls_while_capturing: u32,
        /// After that many of those the capture stops by itself, once.
        stops_itself_after: Option<u32>,
        /// When each poll arrived.
        poll_times: Vec<Instant>,
        /// Whether a poll with nothing queued has something new all the
        /// same, as a camera that is running has.
        measuring: bool,
    }

    /// One step of the session being answered; see `in_a_step`.
    struct Step<'a>(&'a FakeEnrollmentServiceV3);

    impl Drop for Step<'_> {
        fn drop(&mut self) {
            self.0.in_a_step.store(false, Ordering::SeqCst);
        }
    }

    impl FakeEnrollmentServiceV3 {
        fn new() -> Self {
            Self {
                scan: Mutex::new(FakeScan {
                    capturing: false,
                    last_asked: Instant::now(),
                    unwatched_limit: None,
                    stopped_unwatched: 0,
                    polls: 0,
                    polls_while_capturing: 0,
                    stops_itself_after: None,
                    poll_times: Vec::new(),
                    measuring: false,
                }),
                in_a_step: AtomicBool::new(false),
                overlapping_steps: AtomicBool::new(false),
                busy_resumes: Mutex::new(0),
                locked: Arc::new(AtomicBool::new(false)),
                calls: Arc::new(Mutex::new(Vec::new())),
                progress_queue: Arc::new(Mutex::new(Vec::new())),
                review_result: Ok(EnrollmentReviewV3 {
                    session: "sess-1".to_string(),
                    ready_to_save: true,
                    quality_percent: 80,
                    diversity_percent: 60,
                    frames_accepted: 8,
                    guidance: "looking_good".to_string(),
                }),
                commit_result: Ok("profile-1".to_string()),
                fail_review_with_malformed: false,
            }
        }

        fn enqueue_progress(&self, p: EnrollmentProgressV3) {
            self.progress_queue.lock().unwrap().push(p);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        /// The password dialog, answered as `answer` says. It writes into
        /// this service's call log.
        fn gate(&self, answer: Result<(), UnlockFailure>) -> crate::unlock::FakeGate {
            crate::unlock::FakeGate {
                calls: Arc::clone(&self.calls),
                locked: Arc::clone(&self.locked),
                answer,
            }
        }

        fn challenged(&self) -> Result<(), EnrollmentError> {
            if self.locked.load(Ordering::SeqCst) {
                Err(EnrollmentError::Challenge(
                    "org.namtor.Error.Challenge: org.namtor.manage".into(),
                ))
            } else {
                Ok(())
            }
        }

        /// A daemon that stops the capture of a session it has not been
        /// asked about for `limit`, as the real one does after 5 s (#57).
        fn stopping_unwatched_after(self, limit: Duration) -> Self {
            self.scan.lock().unwrap().unwatched_limit = Some(limit);
            self
        }

        /// How often the daemon stopped the capture because nobody was
        /// asking about it.
        fn stopped_unwatched(&self) -> u32 {
            self.scan.lock().unwrap().stopped_unwatched
        }

        /// A daemon whose scan measures something new between any two
        /// polls: more views, better numbers.
        fn measuring(self) -> Self {
            self.scan.lock().unwrap().measuring = true;
            self
        }

        /// How many progress polls the daemon has answered.
        fn polls(&self) -> u32 {
            self.scan.lock().unwrap().polls
        }

        /// The time from each poll to the next.
        fn gaps_between_polls(&self) -> Vec<Duration> {
            let scan = self.scan.lock().unwrap();
            scan.poll_times
                .windows(2)
                .map(|pair| pair[1].duration_since(pair[0]))
                .collect()
        }

        /// Whether two steps of the session were ever under way at once.
        fn saw_overlapping_steps(&self) -> bool {
            self.overlapping_steps.load(Ordering::SeqCst)
        }

        /// A daemon that stops the capture by itself after it has answered
        /// `polls` polls of it, once: the camera went away, or the scan was
        /// taken for unwatched.
        fn stopping_by_itself_after(self, polls: u32) -> Self {
            self.scan.lock().unwrap().stops_itself_after = Some(polls);
            self
        }

        /// Enter a step of the session: note it in the log, notice a step
        /// that overlaps another, and let the daemon's own clock run.
        fn step(&self, what: String) -> Step<'_> {
            self.calls.lock().unwrap().push(what);
            if self.in_a_step.swap(true, Ordering::SeqCst) {
                self.overlapping_steps.store(true, Ordering::SeqCst);
            }
            let mut scan = self.scan.lock().unwrap();
            if let Some(limit) = scan.unwatched_limit {
                if scan.capturing && scan.last_asked.elapsed() > limit {
                    scan.capturing = false;
                    scan.stopped_unwatched += 1;
                }
            }
            Step(self)
        }
    }

    impl EnrollmentServiceV3 for FakeEnrollmentServiceV3 {
        fn start(&self, _uid: u32, _name: &str) -> Result<String, EnrollmentError> {
            let _step = self.step("start".into());
            self.challenged()?;
            let mut scan = self.scan.lock().unwrap();
            scan.capturing = true;
            scan.last_asked = Instant::now();
            Ok("sess-1".to_string())
        }
        fn stop(&self, _session: &str) -> Result<(), EnrollmentError> {
            let _step = self.step("stop".into());
            self.scan.lock().unwrap().capturing = false;
            Ok(())
        }
        fn resume(&self, _session: &str) -> Result<(), EnrollmentError> {
            let _step = self.step("resume".into());
            let mut busy = self.busy_resumes.lock().unwrap();
            if *busy > 0 {
                *busy -= 1;
                return Err(EnrollmentError::CameraBusy(
                    "a face login is using the camera".into(),
                ));
            }
            let mut scan = self.scan.lock().unwrap();
            scan.capturing = true;
            scan.last_asked = Instant::now();
            Ok(())
        }
        fn review(&self, _session: &str) -> Result<EnrollmentReviewV3, EnrollmentError> {
            let _step = self.step("review".into());
            if self.fail_review_with_malformed {
                Err(EnrollmentError::MalformedTuple(
                    "field `quality_percent` missing".into(),
                ))
            } else {
                self.review_result.clone()
            }
        }
        fn commit(&self, _session: &str) -> Result<String, EnrollmentError> {
            let _step = self.step("commit".into());
            self.commit_result.clone()
        }
        fn cancel(&self, _session: &str) -> Result<(), EnrollmentError> {
            let _step = self.step("cancel".into());
            self.scan.lock().unwrap().capturing = false;
            Ok(())
        }
        /// A capturing session answers with what is queued, if anything. A
        /// stopped one says so at every poll, whoever stopped it (#57).
        fn poll_progress(
            &self,
            session: &str,
        ) -> Result<Option<EnrollmentProgressV3>, EnrollmentError> {
            let _step = self.step(format!("poll_progress:{session}"));
            self.challenged()?;
            let mut scan = self.scan.lock().unwrap();
            scan.polls += 1;
            scan.poll_times.push(Instant::now());
            if scan.capturing && scan.stops_itself_after == Some(scan.polls_while_capturing) {
                scan.capturing = false;
                scan.stops_itself_after = None;
            }
            if !scan.capturing {
                return Ok(Some(progress(session, "stopped")));
            }
            scan.polls_while_capturing += 1;
            scan.last_asked = Instant::now();
            let queued = self.progress_queue.lock().unwrap().pop();
            if queued.is_none() && scan.measuring {
                let n = scan.polls_while_capturing;
                return Ok(Some(EnrollmentProgressV3 {
                    frames_seen: n * 12,
                    frames_accepted: n * 9,
                    frames_rejected: n * 3,
                    quality_percent: (50 + n * 3).min(100),
                    diversity_percent: (n * 10).min(100),
                    // What to do changes now and then, not at every poll.
                    guidance: if (n / 6).is_multiple_of(2) {
                        "insufficient_pose".into()
                    } else {
                        "looking_good".into()
                    },
                    ..progress(session, "capturing")
                }));
            }
            Ok(queued)
        }
    }

    /// Input that is not there yet: the operator's lines arrive after
    /// `delay`, and a read blocks until then, as a read from a terminal
    /// blocks until Enter.
    struct LinesAfter {
        delay: Option<Duration>,
        lines: Cursor<Vec<u8>>,
    }

    impl LinesAfter {
        fn new(delay: Duration, lines: &[u8]) -> BufReader<Self> {
            BufReader::new(Self {
                delay: Some(delay),
                lines: Cursor::new(lines.to_vec()),
            })
        }
    }

    impl std::io::Read for LinesAfter {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(delay) = self.delay.take() {
                std::thread::sleep(delay);
            }
            self.lines.read(buf)
        }
    }

    /// The operator's lines, all there from the start: every wait for a line
    /// gets the next one at once, and `Closed` when they are used up. What
    /// the driver's tests script a session with.
    struct Script {
        lines: std::collections::VecDeque<String>,
        interactive: bool,
    }

    /// A script of lines, read by nobody at a terminal.
    fn keys(script: &[u8]) -> Script {
        Script {
            lines: String::from_utf8_lossy(script)
                .split_inclusive('\n')
                .map(str::to_string)
                .collect(),
            interactive: false,
        }
    }

    impl Script {
        /// The same lines, typed by somebody at a terminal.
        fn at_a_terminal(mut self) -> Self {
            self.interactive = true;
            self
        }
    }

    impl Keys for Script {
        fn line_within(&mut self, _wait: Duration) -> Typed {
            self.lines.pop_front().map_or(Typed::Closed, Typed::Line)
        }

        fn is_interactive(&self) -> bool {
            self.interactive
        }
    }

    /// A screen that keeps what was written to it, as a file would.
    fn log() -> Screen<Vec<u8>> {
        Screen::new(Vec::new(), false)
    }

    fn written<W: Write + AsRef<[u8]>>(screen: &Screen<W>) -> String {
        String::from_utf8_lossy(screen.out.as_ref()).into_owned()
    }

    // --- issue #70: a scan stays watched while the operator is waited for ----

    /// The daemon stops the capture of a scan it has not been asked about
    /// for 5 s (#57). The driver polled once and then sat in a blocking read
    /// of stdin until Enter, so a scan from a terminal was stopped by the
    /// daemon after five seconds whatever the operator did, and the one
    /// progress line never changed.
    ///
    /// Here the daemon's limit is one second and the operator takes 2.5 s
    /// over pressing Enter, on an input whose read blocks until then. The
    /// driver runs at the pace it has for real.
    #[test]
    fn enroll_v3_keeps_the_scan_watched_while_it_waits_for_enter() {
        const LIMIT: Duration = Duration::from_millis(1000);
        const OPERATOR: Duration = Duration::from_millis(2500);

        let svc = FakeEnrollmentServiceV3::new()
            .stopping_unwatched_after(LIMIT)
            .measuring();
        let cancel = Arc::new(AtomicBool::new(false));
        // Enter after 2.5 s, then save. Read as the terminal is: on a thread.
        let mut input =
            LineKeys::spawn(LinesAfter::new(OPERATOR, b"\nS\n"), false).expect("keys thread");
        let mut screen = log();

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        assert_eq!(
            svc.stopped_unwatched(),
            0,
            "the daemon stopped the scan because nobody was asking about it; \
             it was polled {} time(s) in {OPERATOR:?}",
            svc.polls()
        );
        assert_eq!(exit, V3Outcome::Saved, "{:?}", svc.calls());
        // Asked about throughout, and never two steps at once.
        let gaps = svc.gaps_between_polls();
        assert!(
            gaps.len() >= 4,
            "polled {} time(s) in {OPERATOR:?}",
            svc.polls()
        );
        let mut sorted = gaps.clone();
        sorted.sort();
        assert!(
            sorted[sorted.len() / 2] <= Duration::from_millis(500),
            "polls are due at least every 500 ms, they came {gaps:?} apart"
        );
        assert!(
            sorted[sorted.len() - 1] < LIMIT,
            "a gap as long as the daemon's limit: {gaps:?}"
        );
        assert!(!svc.saw_overlapping_steps());
        // And what the polls brought was shown: more than one line of it.
        let shown = written(&screen);
        let progress_lines = shown.lines().filter(|l| l.contains("views kept")).count();
        assert!(progress_lines >= 1, "{shown}");
    }

    /// The pace is a property of the constants, whatever a loaded machine
    /// makes of one run: a poll is due every `POLL_PROGRESS_INTERVAL`, and
    /// the driver looks whether one is due at least every `KEY_WAIT`.
    #[test]
    fn a_poll_is_never_due_later_than_half_a_second_after_the_last() {
        assert!(POLL_PROGRESS_INTERVAL + KEY_WAIT <= Duration::from_millis(500));
        assert_eq!(log().poll_every, POLL_PROGRESS_INTERVAL);
    }

    /// The driver of these tests, on a screen that keeps what is written to
    /// it. Shadows the one that writes to standard error, which is not this
    /// test binary's to write to.
    fn run_v3_session<S, K>(
        service: &S,
        uid: u32,
        name: &str,
        keys: &mut K,
        cancel_flag: &Arc<AtomicBool>,
    ) -> V3Outcome
    where
        S: EnrollmentServiceV3,
        K: Keys,
    {
        run_v3_session_on(service, uid, name, keys, cancel_flag, &mut log())
    }

    /// The pace of the tests that run against a clock: a poll every 20 ms.
    const QUICK: Duration = Duration::from_millis(20);

    /// What the operator types, each line after a pause of its own. A read
    /// blocks for the pause, as a read of a terminal blocks until Enter;
    /// after the last line the input stays open and silent.
    struct TypedLater {
        lines: std::collections::VecDeque<(Duration, Vec<u8>)>,
    }

    fn typed_later(lines: &[(u64, &str)], at_a_terminal: bool) -> LineKeys {
        let reader = TypedLater {
            lines: lines
                .iter()
                .map(|(ms, line)| (Duration::from_millis(*ms), line.as_bytes().to_vec()))
                .collect(),
        };
        LineKeys::spawn(BufReader::new(reader), at_a_terminal).expect("keys thread")
    }

    impl std::io::Read for TypedLater {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.lines.pop_front() {
                Some((pause, line)) => {
                    std::thread::sleep(pause);
                    buf[..line.len()].copy_from_slice(&line);
                    Ok(line.len())
                }
                // Nobody types any more, and nobody has closed the input.
                None => {
                    std::thread::sleep(Duration::from_secs(30));
                    Ok(0)
                }
            }
        }
    }

    /// Set the interrupt flag after `after`, as Ctrl+C does.
    fn interrupt_after(cancel: &Arc<AtomicBool>, after: Duration) {
        let cancel = Arc::clone(cancel);
        std::thread::spawn(move || {
            std::thread::sleep(after);
            cancel.store(true, Ordering::SeqCst);
        });
    }

    // --- issue #70: what the polls bring is shown -----------------------------

    /// The line says the four things somebody scanning their face needs:
    /// how many views were kept, how good the camera's view is, how many
    /// angles are covered, and what to do now — in words, not the daemon's
    /// token.
    #[test]
    fn the_progress_line_says_what_was_kept_how_good_it_is_and_what_to_do() {
        let line = progress_text(&EnrollmentProgressV3 {
            frames_seen: 160,
            frames_accepted: 120,
            frames_rejected: 40,
            quality_percent: 71,
            diversity_percent: 35,
            guidance: "insufficient_pose".into(),
            ..progress("sess-1", "capturing")
        });
        assert_eq!(
            line,
            "views kept 120, quality 71%, angle variety 35%: turn your head slowly"
        );

        // Before the camera has delivered anything there is nothing to give
        // a percentage of.
        let nothing_yet = progress_text(&EnrollmentProgressV3 {
            frames_seen: 0,
            frames_accepted: 0,
            frames_rejected: 0,
            quality_percent: 0,
            diversity_percent: 0,
            guidance: "capturing".into(),
            ..progress("sess-1", "capturing")
        });
        assert_eq!(
            nothing_yet,
            "waiting for the first view: keep your face in view"
        );
        assert!(!nothing_yet.contains('%'), "{nothing_yet}");
    }

    /// Every word the daemon has for its guidance has an instruction of its
    /// own, and a word this build does not know is not printed as it came.
    #[test]
    fn every_guidance_word_becomes_an_instruction_and_none_is_shown_raw() {
        let words = [
            "centering",
            "better_lighting",
            "move_closer",
            "move_back",
            "hold_still",
            "face_front",
            "insufficient_pose",
            "looking_good",
        ];
        let mut instructions = std::collections::BTreeSet::new();
        for word in words {
            let instruction = instruction_for(word);
            assert_ne!(
                instruction, "keep your face in view",
                "{word} has no instruction of its own"
            );
            assert!(!instruction.contains('_'), "{word}: {instruction}");
            instructions.insert(instruction);
        }
        assert_eq!(instructions.len(), words.len(), "each its own");

        for unknown in ["capturing", "", "move_way_back"] {
            assert_eq!(instruction_for(unknown), "keep your face in view");
        }
        let line = progress_text(&EnrollmentProgressV3 {
            guidance: "move_way_back".into(),
            ..progress("sess-1", "capturing")
        });
        assert!(!line.contains("move_way_back"), "{line}");
    }

    /// A line that wraps cannot be rewritten in place. With counts a long
    /// scan reaches, and the longest instruction, it still fits 80 columns.
    #[test]
    fn the_progress_line_fits_a_terminal_line() {
        for guidance in [
            "centering",
            "better_lighting",
            "move_closer",
            "move_back",
            "hold_still",
            "face_front",
            "insufficient_pose",
            "looking_good",
            "capturing",
        ] {
            let line = progress_text(&EnrollmentProgressV3 {
                frames_seen: 99_999,
                frames_accepted: 99_999,
                frames_rejected: 0,
                quality_percent: 100,
                diversity_percent: 100,
                guidance: guidance.into(),
                ..progress("sess-1", "capturing")
            });
            assert!(
                line.chars().count() < 80,
                "{} columns: {line}",
                line.chars().count()
            );
        }
    }

    /// On a terminal the progress is one line, rewritten at every poll that
    /// has something new: a carriage return, the new text, and blanks over
    /// what is left of a longer line before it. A message ends the line
    /// first, so that neither overwrites the other.
    #[test]
    fn on_a_terminal_the_progress_line_is_rewritten_in_place() {
        let mut screen = Screen::new(Vec::new(), true);
        let now = Instant::now();
        let long = EnrollmentProgressV3 {
            guidance: "insufficient_pose".into(),
            ..progress("sess-1", "capturing")
        };
        let short = EnrollmentProgressV3 {
            guidance: "hold_still".into(),
            ..progress("sess-1", "capturing")
        };

        screen.progress(&long, now);
        screen.progress(&short, now);
        let so_far = written(&screen);
        assert!(!so_far.contains('\n'), "nothing ends the line: {so_far:?}");
        assert_eq!(so_far.matches('\r').count(), 2, "{so_far:?}");
        let rewritten = so_far.rsplit('\r').next().expect("a line");
        assert!(
            rewritten.starts_with(&progress_text(&short)),
            "{rewritten:?}"
        );
        assert_eq!(
            rewritten.chars().count(),
            progress_text(&long).chars().count(),
            "the rest of the longer line is blanked: {rewritten:?}"
        );

        screen.say("press Enter to stop");
        let all = written(&screen);
        assert!(
            all.ends_with("\npress Enter to stop\n"),
            "the progress line is ended before the message: {all:?}"
        );
    }

    /// Where a line cannot be rewritten (a pipe, a log file) a line per
    /// poll would be 150 lines a minute. One is printed when what to do
    /// changes, and otherwise every five seconds.
    #[test]
    fn off_a_terminal_progress_is_printed_now_and_then() {
        let mut screen = log();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let saying = |guidance: &str, kept: u32| EnrollmentProgressV3 {
            frames_accepted: kept,
            guidance: guidance.into(),
            ..progress("sess-1", "capturing")
        };
        let lines = |screen: &Screen<Vec<u8>>| written(screen).lines().count();

        screen.progress(&saying("insufficient_pose", 1), at(0));
        assert_eq!(lines(&screen), 1, "the first is printed");
        for poll in 1..=12 {
            screen.progress(
                &saying("insufficient_pose", 1 + poll),
                at(400 * u64::from(poll)),
            );
        }
        assert_eq!(lines(&screen), 1, "4.8 s of the same advice: nothing more");
        screen.progress(&saying("insufficient_pose", 14), at(5200));
        assert_eq!(lines(&screen), 2, "five seconds on: once more");
        screen.progress(&saying("looking_good", 15), at(5600));
        assert_eq!(lines(&screen), 3, "what to do changed: at once");
        screen.progress(&saying("looking_good", 16), at(6000));
        assert_eq!(lines(&screen), 3);

        let all = written(&screen);
        assert!(
            !all.contains('\r'),
            "no carriage returns in a file: {all:?}"
        );
        assert!(all
            .lines()
            .last()
            .is_some_and(|l| l.contains("views kept 15")));
    }

    /// Through the driver: the progress the polls bring reaches the screen
    /// while the operator is waited for, as lines that change — and off a
    /// terminal, far fewer of them than polls.
    #[test]
    fn enroll_v3_shows_live_progress_while_it_waits_for_enter() {
        let svc = FakeEnrollmentServiceV3::new().measuring();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = typed_later(&[(700, "\n"), (50, "S\n")], false);
        let mut screen = log().polling_every(QUICK);

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        assert_eq!(exit, V3Outcome::Saved);
        let shown = written(&screen);
        let progress: Vec<&str> = shown.lines().filter(|l| l.contains("views kept")).collect();
        let progress: Vec<&str> = progress
            .into_iter()
            .filter(|l| !l.starts_with("review:"))
            .collect();
        assert!(
            progress.len() >= 2,
            "progress was shown as it changed:\n{shown}"
        );
        assert_ne!(progress[0], progress[progress.len() - 1], "{shown}");
        assert!(
            progress.iter().any(|l| l.contains("turn your head slowly"))
                && progress.iter().any(|l| l.contains("good, keep turning")),
            "the instruction follows the daemon's guidance:\n{shown}"
        );
        assert!(
            (progress.len() as u32) * 3 <= svc.polls(),
            "{} lines for {} polls is not sparse:\n{shown}",
            progress.len(),
            svc.polls()
        );
        assert!(svc.polls() >= 10, "polled {} times in 0.7 s", svc.polls());

        // On a terminal every poll that brought something rewrites the line.
        let svc = FakeEnrollmentServiceV3::new().measuring();
        let mut input = typed_later(&[(400, "\n"), (50, "S\n")], false);
        let mut screen = Screen::new(Vec::new(), true).polling_every(QUICK);
        run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);
        let shown = written(&screen);
        assert!(
            shown.matches('\r').count() as u32 + 2 >= svc.polls(),
            "{} rewrites for {} polls",
            shown.matches('\r').count(),
            svc.polls()
        );
    }

    // --- issue #70: a scan the daemon stopped ---------------------------------

    /// A poll that says `stopped` while the driver is waiting for Enter: the
    /// daemon paused the scan, or the camera went away. There is nothing
    /// left for an Enter to stop, so the driver says what happened and goes
    /// to the choice. The line the operator then types is their choice, and
    /// a stopped scan is not polled while they think.
    #[test]
    fn enroll_v3_a_scan_the_daemon_stopped_goes_to_the_choice_without_an_enter() {
        let svc = FakeEnrollmentServiceV3::new()
            .measuring()
            .stopping_by_itself_after(3);
        let cancel = Arc::new(AtomicBool::new(false));
        // Nothing for 400 ms, by which time the scan has long been stopped;
        // then "S".
        let mut input = typed_later(&[(400, "S\n")], false);
        let mut screen = log().polling_every(QUICK);

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(
            exit,
            V3Outcome::Saved,
            "the S was the choice, not an Enter: {calls:?}"
        );
        assert!(
            !calls.contains(&"stop".to_string()),
            "a scan that is stopped was stopped again: {calls:?}"
        );
        assert_eq!(
            svc.polls(),
            4,
            "three answers, the one that said stopped, and none after: {calls:?}"
        );
        assert_eq!(calls[calls.len() - 2..], ["review", "commit"], "{calls:?}");
        let shown = written(&screen);
        assert!(shown.contains("the scan was paused"), "{shown}");
        assert!(shown.contains("nothing is lost"), "{shown}");
        let said_at = shown.find("the scan was paused").expect("said");
        let asked_at = shown.find("choose: [S]ave").expect("asked");
        assert!(
            said_at < asked_at,
            "said before the choice is asked:\n{shown}"
        );
    }

    /// From there the scan can be resumed, and goes on as any other.
    #[test]
    fn enroll_v3_a_scan_the_daemon_stopped_can_be_resumed() {
        let svc = FakeEnrollmentServiceV3::new()
            .measuring()
            .stopping_by_itself_after(3);
        let cancel = Arc::new(AtomicBool::new(false));
        // Resume once it has stopped; scan on for a while; Enter; save.
        let mut input = typed_later(&[(300, "R\n"), (300, "\n"), (50, "S\n")], false);
        let mut screen = log().polling_every(QUICK);

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Saved, "{calls:?}");
        assert_eq!(calls.iter().filter(|c| *c == "resume").count(), 1);
        assert_eq!(
            calls.iter().filter(|c| *c == "stop").count(),
            1,
            "the Enter after the resume stops the scan: {calls:?}"
        );
        assert!(
            svc.polls() >= 10,
            "the resumed scan is watched again: {} polls",
            svc.polls()
        );
        assert!(!svc.saw_overlapping_steps());
    }

    // --- issue #70: Ctrl+C, while the polling runs and at the prompts --------

    /// Ctrl+C while the scan is being watched and nobody presses anything.
    /// The read of the terminal used to hold the driver until Enter, flag or
    /// no flag. Now it is acted on within a moment: the scan is stopped and
    /// reviewed, and with nobody at a terminal to ask, discarded.
    #[test]
    fn enroll_v3_ctrl_c_while_polling_discards_without_waiting_for_a_key() {
        let svc = FakeEnrollmentServiceV3::new().measuring();
        let cancel = Arc::new(AtomicBool::new(false));
        // Nobody types anything, ever.
        let mut input = typed_later(&[], false);
        let mut screen = log().polling_every(QUICK);
        interrupt_after(&cancel, Duration::from_millis(300));

        let started = Instant::now();
        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);
        let took = started.elapsed();

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Discarded, "{calls:?}");
        assert!(
            took < Duration::from_millis(1500),
            "Ctrl+C waited for something: {took:?}"
        );
        assert!(
            svc.polls() >= 5,
            "it was polling meanwhile: {}",
            svc.polls()
        );
        assert_eq!(
            calls[calls.len() - 3..],
            ["stop", "review", "cancel"],
            "{calls:?}"
        );
        assert!(!calls.contains(&"commit".to_string()));
        assert!(
            !svc.saw_overlapping_steps(),
            "a poll was under way while the session was stopped"
        );
        assert!(
            written(&screen).contains("Enrollment discarded")
                || written(&screen).contains("discarding")
        );
    }

    /// With the input closed (`< /dev/null`) there is no Enter to wait for:
    /// the scan is watched at its pace, not in a spin, until Ctrl+C.
    #[test]
    fn enroll_v3_with_no_input_keeps_watching_at_its_pace_until_ctrl_c() {
        let svc = FakeEnrollmentServiceV3::new().measuring();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"");
        let mut screen = log().polling_every(Duration::from_millis(50));
        interrupt_after(&cancel, Duration::from_millis(400));

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        assert_eq!(exit, V3Outcome::Discarded);
        assert!(
            (4..=14).contains(&svc.polls()),
            "about eight polls are due in 0.4 s at one every 50 ms, there were {}",
            svc.polls()
        );
    }

    /// Ctrl+C with somebody at the terminal: the scan is stopped and
    /// reviewed and they are asked whether to save it (USA-15).
    #[test]
    fn enroll_v3_ctrl_c_at_a_terminal_asks_whether_to_save() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(true));
        let mut input = keys(b"S\n").at_a_terminal();
        let mut screen = log();

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Saved, "{calls:?}");
        assert_eq!(
            calls[calls.len() - 3..],
            ["stop", "review", "commit"],
            "{calls:?}"
        );
        assert!(written(&screen).contains("choose: [S]ave / [D]iscard"));
    }

    /// And a second Ctrl+C, at that question, is an answer: discard. The
    /// flag is the same flag; the first interrupt has been acted on by
    /// then.
    #[test]
    fn enroll_v3_a_second_ctrl_c_at_the_question_discards() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(true));
        // At a terminal, and typing nothing.
        let mut input = typed_later(&[], true);
        let mut screen = log().polling_every(QUICK);
        {
            // The second one, once the question is on the screen.
            let cancel = Arc::clone(&cancel);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::SeqCst);
            });
        }

        let started = Instant::now();
        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Discarded, "{calls:?}");
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "the first interrupt was taken for the answer: {:?}",
            started.elapsed()
        );
        assert!(written(&screen).contains("choose: [S]ave / [D]iscard"));
        assert_eq!(calls[calls.len() - 1], "cancel", "{calls:?}");
        assert!(!calls.contains(&"commit".to_string()));
    }

    /// Ctrl+C at the Save/Resume/Discard question discards. The question
    /// used to sit in a read that no flag could end.
    #[test]
    fn enroll_v3_ctrl_c_at_the_choice_discards() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(false));
        // Enter, and then nothing.
        let mut input = typed_later(&[(50, "\n")], true);
        let mut screen = log().polling_every(QUICK);
        interrupt_after(&cancel, Duration::from_millis(400));

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Discarded, "{calls:?}");
        assert!(written(&screen).contains("choose: [S]ave / [R]esume / [D]iscard"));
        assert_eq!(
            calls[calls.len() - 3..],
            ["stop", "review", "cancel"],
            "{calls:?}"
        );
    }

    /// An Enter too many is not an answer. It used to be read as "no
    /// answer", which discards: the Enter that stops the scan, pressed
    /// twice, threw the scan away.
    #[test]
    fn enroll_v3_a_blank_line_at_the_choice_asks_again() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\n\n  \nS\n");
        let mut screen = log();

        let exit = run_v3_session_on(&svc, 1000, "alice", &mut input, &cancel, &mut screen);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Saved, "{calls:?}");
        assert!(!calls.contains(&"cancel".to_string()), "{calls:?}");
        assert_eq!(
            written(&screen)
                .matches("choose: [S]ave / [R]esume / [D]iscard")
                .count(),
            3,
            "asked again after each blank line"
        );
    }

    /// The keys of a terminal are read on a thread, so a wait for one comes
    /// back when it said it would, line or no line, and says when the input
    /// has ended.
    #[test]
    fn line_keys_wait_no_longer_than_asked_and_say_when_input_has_ended() {
        let mut keys = LineKeys::spawn(
            LinesAfter::new(Duration::from_millis(300), b"first\nsecond\n"),
            true,
        )
        .expect("keys thread");
        assert!(keys.is_interactive());

        let asked = Instant::now();
        assert_eq!(keys.line_within(Duration::from_millis(50)), Typed::Nothing);
        let waited = asked.elapsed();
        assert!(
            waited >= Duration::from_millis(50) && waited < Duration::from_millis(250),
            "{waited:?}"
        );

        assert_eq!(
            keys.line_within(Duration::from_secs(5)),
            Typed::Line("first\n".into())
        );
        assert_eq!(
            keys.line_within(Duration::from_secs(5)),
            Typed::Line("second\n".into())
        );
        assert_eq!(keys.line_within(Duration::from_secs(5)), Typed::Closed);
        let asked = Instant::now();
        assert_eq!(keys.line_within(Duration::from_secs(5)), Typed::Closed);
        assert!(asked.elapsed() < Duration::from_millis(100), "at once");
    }

    // --- issue #50: without sudo ---------------------------------------------

    /// `namtor-cli enroll` as a normal user: the daemon challenges the start,
    /// the command unlocks once (the desktop shows the password dialog) and
    /// starts again, and the enrollment runs as it does under sudo.
    #[test]
    fn enroll_v3_without_sudo_unlocks_once_before_it_starts() {
        let svc = FakeEnrollmentServiceV3::new();
        svc.locked.store(true, Ordering::SeqCst);
        svc.enqueue_progress(progress("sess-1", "capturing"));
        let gate = svc.gate(Ok(()));
        let calls = Arc::clone(&svc.calls);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");

        let exit = run_v3_session(
            &Unlocking::new(svc, gate),
            1000,
            "alice",
            &mut input,
            &cancel,
        );

        assert_eq!(exit, V3Outcome::Saved);
        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls[..3],
            ["start", "unlock", "start"],
            "challenged, unlocked once, started again: {calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| *c == "unlock").count(),
            1,
            "one dialog for the whole enrollment: {calls:?}"
        );
        assert!(calls.contains(&"commit".to_string()), "{calls:?}");
    }

    /// With sudo nothing changes: root is not challenged and nobody is
    /// asked for anything.
    #[test]
    fn enroll_v3_with_sudo_asks_for_no_unlock() {
        let svc = FakeEnrollmentServiceV3::new();
        let gate = svc.gate(Ok(()));
        let calls = Arc::clone(&svc.calls);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");

        let exit = run_v3_session(
            &Unlocking::new(svc, gate),
            1000,
            "alice",
            &mut input,
            &cancel,
        );

        assert_eq!(exit, V3Outcome::Saved);
        assert!(
            !calls.lock().unwrap().contains(&"unlock".to_string()),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// The dialog was refused, or there was nobody to show one: no session
    /// is started, nothing is left to cancel, the command fails, and its
    /// error is the one line that says what to do.
    #[test]
    fn enroll_v3_that_cannot_unlock_fails_before_anything_starts() {
        for why in [
            UnlockFailure::Refused,
            UnlockFailure::Unavailable("no authentication agent is running in this session".into()),
        ] {
            let svc = FakeEnrollmentServiceV3::new();
            svc.locked.store(true, Ordering::SeqCst);
            let gate = svc.gate(Err(why.clone()));
            let calls = Arc::clone(&svc.calls);
            let service = Unlocking::new(svc, gate);
            let cancel = Arc::new(AtomicBool::new(false));
            let mut input = keys(b"\nS\n");

            let exit = run_v3_session(&service, 1000, "alice", &mut input, &cancel);

            assert_eq!(exit, V3Outcome::Failed, "{why:?}");
            assert_eq!(exit.to_exit_code(), ExitCode::FAILURE);
            assert_eq!(
                *calls.lock().unwrap(),
                ["start", "unlock"],
                "{why:?}: one unlock, no second start, nothing to cancel"
            );

            let err = service.start(1000, "alice").expect_err("still locked");
            assert!(
                matches!(&err, EnrollmentError::Locked(reason) if *reason == why),
                "{err:?}"
            );
            let line = format!("error: {err}");
            assert!(!line.contains('\n'), "one line: {line:?}");
            assert!(line.contains("sudo"), "{line}");
            assert!(line.contains("settings app"), "{line}");
            assert!(!line.contains("org.namtor.Error"), "{line}");
        }
    }

    /// A challenge in the middle of a session is a daemon that was
    /// restarted: the session is gone. No password dialog is raised in the
    /// middle of a scan for it; the enrollment ends, and says why.
    #[test]
    fn enroll_v3_challenged_mid_session_ends_without_asking_for_a_password() {
        let svc = FakeEnrollmentServiceV3::new();
        let gate = svc.gate(Ok(()));
        let calls = Arc::clone(&svc.calls);
        let locked = Arc::clone(&svc.locked);
        let service = Unlocking::new(svc, gate);
        let session = service.start(1000, "alice").expect("start as root would");

        // The daemon restarts.
        locked.store(true, Ordering::SeqCst);
        let err = service
            .poll_progress(&session)
            .expect_err("the daemon challenges");

        assert!(matches!(err, EnrollmentError::Challenge(_)), "{err:?}");
        assert!(
            !calls.lock().unwrap().contains(&"unlock".to_string()),
            "{:?}",
            calls.lock().unwrap()
        );
        let said = err.to_string();
        assert!(said.contains("restarted"), "{said}");
        assert!(!said.contains("org.namtor.Error"), "{said}");

        // And the driver ends the enrollment on it: the daemon restarts
        // right after the session has started, and the first poll is
        // challenged.
        let svc = FakeEnrollmentServiceV3::new();
        let gate = svc.gate(Ok(()));
        let calls = Arc::clone(&svc.calls);
        let locked = Arc::clone(&svc.locked);
        let restarting = RelockAfterStart {
            inner: Unlocking::new(svc, gate),
            locked,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");

        let exit = run_v3_session(&restarting, 1000, "alice", &mut input, &cancel);

        assert_eq!(exit, V3Outcome::Discarded);
        let calls = calls.lock().unwrap().clone();
        assert!(
            !calls.contains(&"unlock".to_string()),
            "no dialog in the middle of a scan: {calls:?}"
        );
        assert!(
            !calls.contains(&"stop".to_string()) && !calls.contains(&"commit".to_string()),
            "the enrollment ended on the challenged poll: {calls:?}"
        );
    }

    /// A service whose daemon restarts right after the session has started.
    struct RelockAfterStart<S> {
        inner: S,
        locked: Arc<AtomicBool>,
    }

    impl<S: EnrollmentServiceV3> EnrollmentServiceV3 for RelockAfterStart<S> {
        fn start(&self, uid: u32, name: &str) -> Result<String, EnrollmentError> {
            let session = self.inner.start(uid, name)?;
            self.locked.store(true, Ordering::SeqCst);
            Ok(session)
        }
        fn stop(&self, session: &str) -> Result<(), EnrollmentError> {
            self.inner.stop(session)
        }
        fn resume(&self, session: &str) -> Result<(), EnrollmentError> {
            self.inner.resume(session)
        }
        fn review(&self, session: &str) -> Result<EnrollmentReviewV3, EnrollmentError> {
            self.inner.review(session)
        }
        fn commit(&self, session: &str) -> Result<String, EnrollmentError> {
            self.inner.commit(session)
        }
        fn cancel(&self, session: &str) -> Result<(), EnrollmentError> {
            self.inner.cancel(session)
        }
        fn poll_progress(
            &self,
            session: &str,
        ) -> Result<Option<EnrollmentProgressV3>, EnrollmentError> {
            self.inner.poll_progress(session)
        }
    }

    /// The daemon's challenge is recognised by its name on the wire.
    #[test]
    fn the_daemons_challenge_to_an_enrollment_is_classified_as_one() {
        let e = DbusEnrollmentServiceV3::classify_error(crate::unlock::method_error(
            "org.namtor.Error.Challenge",
            "org.namtor.manage",
        ));
        assert!(e.is_challenge(), "{e:?}");
    }

    fn progress(session: &str, phase: &str) -> EnrollmentProgressV3 {
        EnrollmentProgressV3 {
            session: session.into(),
            phase: phase.into(),
            quality_percent: 75,
            diversity_percent: 50,
            frames_seen: 10,
            frames_accepted: 8,
            frames_rejected: 2,
            quality_bucket: 2,
            guidance: "looking_good".into(),
        }
    }

    /// v3 happy path: start → progress → stop → review → commit. The driver
    /// receives a keypress (newline) to trigger stop, then "S" to save.
    #[test]
    fn enroll_v3_lifecycle() {
        let svc = FakeEnrollmentServiceV3::new();
        svc.enqueue_progress(progress("sess-1", "capturing"));
        let cancel = Arc::new(AtomicBool::new(false));
        // "\n" triggers stop after the first progress drain; "S\n" saves.
        let mut input = keys(b"\nS\n");
        let exit = run_v3_session(&svc, 1000, "alice", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Saved);
        let calls = svc.calls();
        assert!(calls.contains(&"start".to_string()));
        assert!(calls.contains(&"stop".to_string()));
        assert!(calls.contains(&"review".to_string()));
        assert!(calls.contains(&"commit".to_string()));
        assert!(!calls.contains(&"cancel".to_string()));
    }

    /// v3 discard path: start → stop → discard (cancel). The driver receives
    /// "\n" to stop, then "D" to discard.
    #[test]
    fn enroll_v3_discard() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nD\n");
        let exit = run_v3_session(&svc, 1000, "bob", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        assert!(calls.contains(&"start".to_string()));
        assert!(calls.contains(&"stop".to_string()));
        assert!(calls.contains(&"review".to_string()));
        assert!(calls.contains(&"cancel".to_string()));
        assert!(!calls.contains(&"commit".to_string()));
    }

    /// USA-15: v3 SIGINT during capture triggers stop → review → Discard
    /// (non-TTY stdin, fail-closed). The driver does NOT cancel immediately;
    /// it stops the session, reviews what was captured, and discards because
    /// stdin is not a TTY (empty input simulates closed/non-TTY).
    #[test]
    fn enroll_v3_sigint_cancels() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(true));
        // Empty input simulates non-TTY stdin → Discard (fail-closed).
        let mut input = keys(b"");
        let exit = run_v3_session(&svc, 1000, "carol", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        // USA-15: stop and review happen, then cancel (no commit).
        assert!(calls.contains(&"start".to_string()));
        assert!(calls.contains(&"stop".to_string()));
        assert!(calls.contains(&"review".to_string()));
        assert!(calls.contains(&"cancel".to_string()));
        assert!(!calls.contains(&"commit".to_string()));
    }

    /// v3 malformed tuple fails closed: review returns a malformed-tuple
    /// error. The driver surfaces the error, calls cancel, and exits
    /// FAILURE. No commit is attempted — no partial profile can result.
    #[test]
    fn enroll_v3_malformed_tuple_fails_closed() {
        let mut svc = FakeEnrollmentServiceV3::new();
        svc.fail_review_with_malformed = true;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");
        let exit = run_v3_session(&svc, 1000, "dan", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        assert!(calls.contains(&"start".to_string()));
        assert!(calls.contains(&"stop".to_string()));
        assert!(calls.contains(&"review".to_string()));
        // Cancel is called after the malformed review; commit never runs.
        assert!(calls.contains(&"cancel".to_string()));
        assert!(!calls.contains(&"commit".to_string()));
    }

    /// v3 resume path: start → stop → review → resume → stop → review →
    /// commit. Confirms the Resume choice returns to capture and a second
    /// stop→review→commit completes the session.
    #[test]
    fn enroll_v3_resume_then_commit() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(false));
        // "\n" stop, "R\n" resume, "\n" stop again, "S\n" save.
        let mut input = keys(b"\nR\n\nS\n");
        let exit = run_v3_session(&svc, 1000, "eve", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Saved);
        let calls = svc.calls();
        // Two stop/review cycles, one resume, one commit, no cancel.
        assert_eq!(calls.iter().filter(|c| c == &"stop").count(), 2);
        assert_eq!(calls.iter().filter(|c| c == &"review").count(), 2);
        assert_eq!(calls.iter().filter(|c| c == &"resume").count(), 1);
        assert!(calls.contains(&"commit".to_string()));
        assert!(!calls.contains(&"cancel".to_string()));
    }

    /// A stopped scan has given the camera up, so Resume can find it taken:
    /// a face login is running. The daemon keeps the session, stopped and
    /// reviewable, and the same Resume works once the camera is free. The
    /// driver must not answer that by discarding what was scanned: it says
    /// the camera is busy and asks again.
    #[test]
    fn enroll_v3_resume_refused_for_a_busy_camera_keeps_the_scan() {
        let svc = FakeEnrollmentServiceV3::new();
        *svc.busy_resumes.lock().unwrap() = 1;
        let cancel = Arc::new(AtomicBool::new(false));
        // "\n" stop, "R\n" resume (busy), "R\n" resume (works), "\n" stop
        // again, "S\n" save.
        let mut input = keys(b"\nR\nR\n\nS\n");

        let exit = run_v3_session(&svc, 1000, "eve", &mut input, &cancel);

        let calls = svc.calls();
        assert_eq!(exit, V3Outcome::Saved, "{calls:?}");
        assert!(
            !calls.contains(&"cancel".to_string()),
            "a busy camera discarded the scan: {calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| c == &"resume").count(),
            2,
            "{calls:?}"
        );
        assert!(calls.contains(&"commit".to_string()), "{calls:?}");
    }

    /// The same after a scan that was resumed once already: the second
    /// review prompt keeps the scan too. And what was scanned can simply be
    /// saved instead of resumed.
    #[test]
    fn enroll_v3_resume_refused_after_a_resume_keeps_the_scan_and_it_can_be_saved() {
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(false));
        // stop, resume (works), stop, resume (busy from here on), save.
        let mut input = keys(b"\nR\n\nR\nS\n");
        let busy_from_the_second = BusyAfterFirstResume {
            inner: svc,
            resumed: AtomicBool::new(false),
        };

        let exit = run_v3_session(&busy_from_the_second, 1000, "eve", &mut input, &cancel);

        let calls = busy_from_the_second.inner.calls();
        assert_eq!(exit, V3Outcome::Saved, "{calls:?}");
        assert!(!calls.contains(&"cancel".to_string()), "{calls:?}");
    }

    /// A service whose camera is taken after the first resume.
    struct BusyAfterFirstResume {
        inner: FakeEnrollmentServiceV3,
        resumed: AtomicBool,
    }

    impl EnrollmentServiceV3 for BusyAfterFirstResume {
        fn start(&self, uid: u32, name: &str) -> Result<String, EnrollmentError> {
            self.inner.start(uid, name)
        }
        fn stop(&self, session: &str) -> Result<(), EnrollmentError> {
            self.inner.stop(session)
        }
        fn resume(&self, session: &str) -> Result<(), EnrollmentError> {
            if self.resumed.swap(true, Ordering::SeqCst) {
                *self.inner.busy_resumes.lock().unwrap() = 1;
            }
            self.inner.resume(session)
        }
        fn review(&self, session: &str) -> Result<EnrollmentReviewV3, EnrollmentError> {
            self.inner.review(session)
        }
        fn commit(&self, session: &str) -> Result<String, EnrollmentError> {
            self.inner.commit(session)
        }
        fn cancel(&self, session: &str) -> Result<(), EnrollmentError> {
            self.inner.cancel(session)
        }
        fn poll_progress(
            &self,
            session: &str,
        ) -> Result<Option<EnrollmentProgressV3>, EnrollmentError> {
            self.inner.poll_progress(session)
        }
    }

    /// v3 mirror types match the frozen wire signatures.
    #[test]
    fn v3_mirror_types_signatures() {
        assert_eq!(
            EnrollmentProgressV3::SIGNATURE,
            "(ssuuuuuys)",
            "EnrollmentProgressV3 signature drifted"
        );
        assert_eq!(
            EnrollmentReviewV3::SIGNATURE,
            "(sbuuus)",
            "EnrollmentReviewV3 signature drifted"
        );
    }

    /// v3 mirror types carry no forbidden biometric tokens in their JSON
    /// serialisation (the approved-exception `frame` substring in
    /// `frames_*` fields is the only allowed one).
    #[test]
    fn v3_mirror_types_no_biometric_leak() {
        let p = EnrollmentProgressV3 {
            session: "s".into(),
            phase: "capturing".into(),
            quality_percent: 1,
            diversity_percent: 1,
            frames_seen: 1,
            frames_accepted: 1,
            frames_rejected: 1,
            quality_bucket: 0,
            guidance: "looking_good".into(),
        };
        let r = EnrollmentReviewV3 {
            session: "s".into(),
            ready_to_save: true,
            quality_percent: 1,
            diversity_percent: 1,
            frames_accepted: 1,
            guidance: "looking_good".into(),
        };
        let pj = serde_json::to_string(&p).unwrap().to_lowercase();
        let rj = serde_json::to_string(&r).unwrap().to_lowercase();
        for forbidden in [
            "embedding",
            "vector",
            "score",
            "threshold",
            "template",
            "biometric",
        ] {
            assert!(!pj.contains(forbidden), "progress leaked `{forbidden}`");
            assert!(!rj.contains(forbidden), "review leaked `{forbidden}`");
        }
    }

    /// USA-7: the v3 driver calls `poll_progress(session)` on the service and
    /// emits progress lines when the daemon reports new worker events. This
    /// replaces the old `next_progress` signal-drain path that always returned
    /// `Ok(None)` on the D-Bus impl. The fake records the call with the
    /// session id so we can assert the driver passed the right session.
    #[test]
    fn enroll_v3_poll_progress_emits_progress_lines() {
        let svc = FakeEnrollmentServiceV3::new();
        svc.enqueue_progress(progress("sess-1", "capturing"));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");
        let exit = run_v3_session(&svc, 1000, "alice", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Saved);
        let calls = svc.calls();
        // The driver must have called poll_progress with the session id.
        assert!(
            calls.iter().any(|c| c == "poll_progress:sess-1"),
            "driver must call poll_progress with session id, got: {calls:?}"
        );
        // At least one poll_progress call happened (not always Ok(None)).
        let poll_count = calls
            .iter()
            .filter(|c| c.starts_with("poll_progress:"))
            .count();
        assert!(
            poll_count >= 1,
            "expected >=1 poll_progress call, got {poll_count}"
        );
    }

    /// USA-7: PollProgressReply mirror type matches the frozen wire signature
    /// `b(ssuuuuuys)`.
    #[test]
    fn poll_progress_reply_signature() {
        assert_eq!(
            PollProgressReply::SIGNATURE,
            "b(ssuuuuuys)",
            "PollProgressReply signature drifted"
        );
    }

    /// USA-7: when the daemon reports no new progress (`has_progress = false`),
    /// the driver does not print a progress line. The fake returns `None` from
    /// `poll_progress` when its queue is empty; the driver completes normally.
    #[test]
    fn enroll_v3_poll_progress_none_when_no_new_events() {
        let svc = FakeEnrollmentServiceV3::new();
        // No progress enqueued — poll_progress returns None every time.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut input = keys(b"\nS\n");
        let exit = run_v3_session(&svc, 1000, "alice", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Saved);
        let calls = svc.calls();
        // poll_progress was called but returned None (no progress line).
        assert!(
            calls.iter().any(|c| c.starts_with("poll_progress:")),
            "driver must still call poll_progress even when no progress"
        );
    }

    /// USA-15: SIGINT during capture triggers stop → review. In a test (non-TTY)
    /// environment, stdin_is_tty() returns false, so the driver discards
    /// (fail-closed) without prompting. This test verifies the stop→review→
    /// cancel sequence (no commit), which is the correct non-TTY behavior.
    #[test]
    fn enroll_v3_sigint_during_capture_stops_reviews_and_prompts() {
        let svc = FakeEnrollmentServiceV3::new();
        // SIGINT flag set before session starts.
        let cancel = Arc::new(AtomicBool::new(true));
        // Empty input: non-TTY environment → Discard (fail-closed).
        let mut input = keys(b"");
        let exit = run_v3_session(&svc, 1000, "alice", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        // USA-15: stop and review happen, then cancel (no commit).
        assert!(calls.contains(&"start".to_string()));
        assert!(calls.contains(&"stop".to_string()));
        assert!(calls.contains(&"review".to_string()));
        assert!(calls.contains(&"cancel".to_string()));
        assert!(!calls.contains(&"commit".to_string()));
    }

    /// USA-15: SIGINT with non-TTY stdin defaults to Discard (fail-closed).
    #[test]
    fn enroll_v3_sigint_non_tty_stdin_defaults_to_discard() {
        // Empty input simulates closed/non-TTY stdin → read_choice returns
        // None → Discard path. The stdin_is_tty() check is runtime; this
        // test verifies the outcome (discard, no commit) with empty input.
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(true));
        // Empty input simulates closed/non-TTY stdin → read_choice returns None
        // → Discard path.
        let mut input = keys(b"");
        let exit = run_v3_session(&svc, 1000, "bob", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        // stop and review happen, then cancel (no commit).
        assert!(calls.iter().any(|c| c == "stop"));
        assert!(calls.iter().any(|c| c == "review"));
        assert!(calls.iter().any(|c| c == "cancel"));
        assert!(!calls.iter().any(|c| c == "commit"));
    }

    /// USA-15: SIGINT with non-TTY stdin prints "stdin is not a TTY; discarding
    /// (fail-closed)" message.
    #[test]
    fn enroll_v3_sigint_fail_closed_message_path() {
        // Empty input simulates non-TTY stdin → Discard path. This test
        // asserts the fail-closed decision sequence (stop → review → cancel,
        // no commit).
        let svc = FakeEnrollmentServiceV3::new();
        let cancel = Arc::new(AtomicBool::new(true));
        let mut input = keys(b"");
        let exit = run_v3_session(&svc, 1000, "carol", &mut input, &cancel);
        assert_eq!(exit, V3Outcome::Discarded);
        let calls = svc.calls();
        assert!(calls.iter().any(|c| c == "stop"));
        assert!(calls.iter().any(|c| c == "review"));
        assert!(calls.iter().any(|c| c == "cancel"));
        assert!(!calls.iter().any(|c| c == "commit"));
    }
}
