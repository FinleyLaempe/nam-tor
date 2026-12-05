// SPDX-License-Identifier: GPL-3.0-only
//! D-Bus wire types for `org.namtor.Manager` (v1), `org.namtor.Manager2` (v2),
//! and `org.namtor.Manager3` (v3) on the **system bus** (spec §9.1).
//!
//! These types are the single source of truth shared by the UI crate
//! (namtor-ui) and namtor-cli, so the front-ends cannot drift. Wire
//! signatures are frozen in `docs/evidence/dbus-contract-v3.xml` and mirrored
//! here byte-for-byte. The `zvariant::Type` derive ensures the Rust structs
//! serialize to the correct D-Bus signatures.
//!
//! Privacy invariant (asserted by `tests/privacy_scan.rs`): none of these
//! types carry embeddings, raw frames, match scores, or thresholds. The UI
//! only ever sees names, booleans, counts, quality *labels*, and timestamps.
//! There are two exceptions, each kept apart from every other type here:
//! while a person is enrolling, a small picture of what the camera sees
//! ([`PreviewFrame`], issue #47); and, when somebody who has unlocked the
//! manager asks for a recognition test, how similar their face was
//! ([`RecognitionReport`], issue #51).

use std::fmt;

use serde::{Deserialize, Serialize};
use zbus::zvariant::Type;

// ---------------------------------------------------------------------------
// v1 types — org.namtor.Manager
// ---------------------------------------------------------------------------

/// Opaque identifier for a named face profile (D-Bus: `s`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProfileId(pub String);

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Opaque identifier for an in-flight enrollment session (D-Bus: `s`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Public profile record returned by `ListProfiles` (wire `(ssbtt)`).
///
/// Fields are deliberately coarse: a display name, an enabled flag, and two
/// timestamps. `last_used` is `0` when the profile has never authenticated
/// (the daemon uses a bare `u64`, not an `Option`, on the wire). No
/// biometric data, no scores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ProfileInfo {
    /// Stable profile id.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Whether the profile is enabled for authentication.
    pub enabled: bool,
    /// Unix-epoch seconds (wire `t`).
    pub created: u64,
    /// Unix-epoch seconds; `0` if the profile has never authenticated.
    pub last_used: u64,
}

/// Live enrollment progress emitted by the `EnrollmentProgress` signal
/// (wire `(susu)`). The UI shows *both* the approved metrics (frames
/// captured, coverage %) *and* the human-readable quality label
/// ("low"/"medium"/"high"). The label is a coarse bucket so the user
/// cannot reverse-engineer a threshold from the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct EnrollmentProgress {
    /// Enrollment session id.
    pub session_id: String,
    /// Approved capture count.
    pub frames_captured: u32,
    /// Coarse quality bucket.
    pub quality: QualityLabel,
    /// Coverage percentage (0-100).
    pub coverage_percent: u32,
}

/// Three-bucket quality label (wire `s`, lowercase). The UI must render
/// this verbatim — it is the only quality signal a user sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[zvariant(signature = "s", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum QualityLabel {
    /// Low quality.
    Low,
    /// Medium quality.
    Medium,
    /// High quality.
    High,
}

impl QualityLabel {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Coarse outcome of `ReviewProfile` (wire `(sbs)`): the reviewed profile
/// id, whether re-enrollment is recommended, and a quality label. No score,
/// no threshold, no embedding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ReviewOutcome {
    /// Reviewed profile id.
    pub profile_id: String,
    /// Whether re-enrollment is recommended.
    pub needs_reenroll: bool,
    /// Coarse quality bucket.
    pub quality: QualityLabel,
}

/// Snapshot returned by `GetStatus` (wire `(ua(ssbtt)b)`). Carries the
/// negotiated API version, the caller's profile list, and whether the IR
/// emitter is currently armed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct StatusReport {
    /// Negotiated API version.
    pub api_version: u32,
    /// Caller's profile list.
    pub profiles: Vec<ProfileInfo>,
    /// Whether the IR emitter is currently armed.
    pub emitter_armed: bool,
}

// ---------------------------------------------------------------------------
// v2 types — org.namtor.Manager2
// ---------------------------------------------------------------------------

/// v2: PAM service compatibility classification (wire `s`, lowercase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[zvariant(signature = "s", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum PamServiceCompatibility {
    /// Safe to enable — has password fallback, not deny-first.
    Safe,
    /// Unsupported — risky stack shape (deny-first, no fallback, malformed).
    Unsupported,
    /// Risky — can be enabled but high-impact (login, sudo, su, polkit).
    Risky,
}

impl PamServiceCompatibility {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Unsupported => "unsupported",
            Self::Risky => "risky",
        }
    }
}

/// v2: Sealing mechanism backing template storage (wire `s`, lowercase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[zvariant(signature = "s", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ProtectionKeyKind {
    /// TPM2 2.0 sealed (hardware-bound).
    Tpm2,
    /// Software AES-256-GCM (file fallback).
    Software,
}

impl ProtectionKeyKind {
    /// Wire string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tpm2 => "tpm2",
            Self::Software => "software",
        }
    }
}

/// v2: Descriptor of a detected PAM auth service (wire `(ssbss)`). Returned
/// by `ListPamServices`. Carries no biometric material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PamServiceInfo {
    /// Stable service id (e.g. `"gdm-password"`, `"sddm"`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Whether namtor is currently enabled for this service.
    pub enabled: bool,
    /// Compatibility classification.
    pub compatibility: PamServiceCompatibility,
    /// Human-readable description.
    pub description: String,
}

/// v2: Template storage protection status (wire `(sbs)`). Returned by
/// `GetProtectionStatus`. Carries no sealing material — only the sealing
/// *kind*, TPM presence, and a human-readable warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ProtectionStatus {
    /// Active sealing mechanism.
    pub sealing: ProtectionKeyKind,
    /// Whether a TPM2 device is present on the system.
    pub has_tpm: bool,
    /// Human-readable warning (empty when protection is hardware-bound).
    pub warning: String,
}

// ---------------------------------------------------------------------------
// v3 types — org.namtor.Manager3
// ---------------------------------------------------------------------------

/// v3 interface version. Mirrors `namtor_daemon::manager::contract::API_VERSION_V3`.
pub const API_VERSION_V3: u32 = 3;

/// Closed live-guidance enum (wire `s`, snake_case). Mirrors the daemon's
/// `observation::Guidance` enum. The UI maps each variant to a human-readable
/// string client-side; no biometric data crosses this surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[zvariant(signature = "s", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Guidance {
    /// Center the face.
    Centering,
    /// Find better lighting.
    BetterLighting,
    /// Move closer.
    MoveCloser,
    /// Move back a little.
    MoveBack,
    /// Hold still.
    HoldStill,
    /// Face the camera directly.
    FaceFront,
    /// Adjust pose.
    InsufficientPose,
    /// Looking good — keep going.
    LookingGood,
    /// Capturing.
    Capturing,
}

impl Guidance {
    /// Human-readable label for the UI. These are plain English strings,
    /// translatable later via gettext.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Centering => "Center your face",
            Self::BetterLighting => "Find better lighting",
            Self::MoveCloser => "Move closer",
            Self::MoveBack => "Move back a little",
            Self::HoldStill => "Hold still",
            Self::FaceFront => "Face the camera directly",
            Self::InsufficientPose => "Adjust your pose",
            Self::LookingGood => "Looking good — keep going",
            Self::Capturing => "Capturing...",
        }
    }

    /// Snake_case wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Centering => "centering",
            Self::BetterLighting => "better_lighting",
            Self::MoveCloser => "move_closer",
            Self::MoveBack => "move_back",
            Self::HoldStill => "hold_still",
            Self::FaceFront => "face_front",
            Self::InsufficientPose => "insufficient_pose",
            Self::LookingGood => "looking_good",
            Self::Capturing => "capturing",
        }
    }

    /// Parse a snake_case wire string back to the enum. Returns `None` for
    /// unknown values (the UI treats unknown guidance as no guidance).
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "centering" => Some(Self::Centering),
            "better_lighting" => Some(Self::BetterLighting),
            "move_closer" => Some(Self::MoveCloser),
            "move_back" => Some(Self::MoveBack),
            "hold_still" => Some(Self::HoldStill),
            "face_front" => Some(Self::FaceFront),
            "insufficient_pose" => Some(Self::InsufficientPose),
            "looking_good" => Some(Self::LookingGood),
            "capturing" => Some(Self::Capturing),
            _ => None,
        }
    }
}

/// v3 enrollment progress emitted by the `EnrollmentProgress` signal (wire
/// `(ssuuuuuys)`). `quality_percent` is capture suitability, NOT
/// authentication accuracy. `quality_bucket` is a coarse byte label
/// (0=low, 1=medium, 2=high). `guidance` is a closed enum string mapped
/// client-side. No biometric material crosses this surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct EnrollmentProgressV3 {
    /// Enrollment session id.
    pub session: String,
    /// Current lifecycle phase (e.g. "capturing", "stopped").
    pub phase: String,
    /// Capture suitability percentage (0-100), NOT authentication accuracy.
    pub quality_percent: u32,
    /// Pose/angle diversity percentage (0-100).
    pub diversity_percent: u32,
    /// Total captures observed by the daemon.
    pub frames_seen: u32,
    /// Captures accepted into the reservoir.
    pub frames_accepted: u32,
    /// Captures rejected by quality filtering.
    pub frames_rejected: u32,
    /// Coarse quality bucket: 0=low, 1=medium, 2=high.
    pub quality_bucket: u8,
    /// Human-readable guidance enum value mapped client-side.
    pub guidance: String,
}

/// v3 review snapshot returned by `ReviewEnrollment` (wire `(sbuuus)`).
/// Session-scoped summary of a stopped enrollment. No biometric material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct EnrollmentReviewV3 {
    /// Enrollment session id.
    pub session: String,
    /// Whether the reservoir is ready to commit.
    pub ready_to_save: bool,
    /// Capture suitability percentage (0-100), NOT authentication accuracy.
    pub quality_percent: u32,
    /// Pose/angle diversity percentage (0-100).
    pub diversity_percent: u32,
    /// Captures accepted into the reservoir.
    pub frames_accepted: u32,
    /// Human-readable guidance enum value mapped client-side.
    pub guidance: String,
}

// ---------------------------------------------------------------------------
// Preview — org.namtor.Preview1
// ---------------------------------------------------------------------------

/// What the camera sees, small, for the person enrolling to centre their face
/// by (issue #47). Returned by `org.namtor.Preview1.GetFrame` (wire `uuay`):
/// 8-bit grey, `width * height` samples row by row from the top left, neither
/// side longer than 320.
///
/// The daemon hands it to the connection that started the enrollment session
/// and to nobody else, on request only, and keeps it no longer than the
/// session is capturing. This side keeps the same discipline by construction:
/// the type is not `Serialize`, so it cannot be put into a view model, a file
/// or a JSON log line, and its `Debug` prints the size and nothing of the
/// picture. Show it and let it go.
#[derive(Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    /// Samples per row.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// `width * height` grey samples.
    pub pixels: Vec<u8>,
}

impl PreviewFrame {
    /// A frame from the three values on the wire. `Ok(None)` for `0, 0, []`,
    /// which is how the daemon says it has no frame; an error for a reply
    /// whose sample count is not `width * height`, so that nothing downstream
    /// has to index a buffer on trust.
    pub fn from_wire(width: u32, height: u32, pixels: Vec<u8>) -> ManagerResult<Option<Self>> {
        if width == 0 && height == 0 && pixels.is_empty() {
            return Ok(None);
        }
        let expected = (width as usize).checked_mul(height as usize);
        if width == 0 || height == 0 || expected != Some(pixels.len()) {
            return Err(ManagerError::Transport(format!(
                "GetFrame: {} samples for a {width}x{height} frame",
                pixels.len()
            )));
        }
        Ok(Some(Self {
            width,
            height,
            pixels,
        }))
    }
}

impl fmt::Debug for PreviewFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreviewFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Recognition test — org.namtor.Test1
// ---------------------------------------------------------------------------

/// What a recognition test concluded (wire `s`, snake_case).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecognitionVerdict {
    /// The face was recognised: a login would have succeeded.
    Match,
    /// A face was seen and was not recognised.
    NoMatch,
    /// No face was found in what the camera saw.
    NoFace,
    /// The user has no profile to compare with.
    NoProfile,
}

impl RecognitionVerdict {
    /// Snake_case wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::NoMatch => "no_match",
            Self::NoFace => "no_face",
            Self::NoProfile => "no_profile",
        }
    }

    /// Parse the wire string. `None` for a word this build does not know.
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "match" => Some(Self::Match),
            "no_match" => Some(Self::NoMatch),
            "no_face" => Some(Self::NoFace),
            "no_profile" => Some(Self::NoProfile),
            _ => None,
        }
    }
}

/// Whether the liveness check passed (wire `s`, snake_case). The daemon says
/// this much and nothing about which check or by how much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessCheck {
    /// The face in front of the camera was taken for a live one.
    Passed,
    /// It was not.
    Failed,
    /// The test ended before there was anything to check.
    NotChecked,
}

impl LivenessCheck {
    /// Snake_case wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NotChecked => "not_checked",
        }
    }

    /// Parse the wire string. `None` for a word this build does not know.
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "not_checked" => Some(Self::NotChecked),
            _ => None,
        }
    }
}

/// The result of a recognition test (issue #51), as returned by
/// `org.namtor.Test1.Recognize` (wire `suus`).
///
/// This is the one place a similarity leaves the daemon. It is given to a
/// connection that has unlocked the manager, about its own user, on request,
/// and it is for the screen: like [`PreviewFrame`], the type is not
/// `Serialize`, so it cannot become part of a view model, a file or a JSON
/// log line, and its `Debug` leaves the two numbers out.
///
/// The numbers are a similarity and the similarity a login accepts from.
/// Neither is a probability, and nothing that shows them may call them one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RecognitionReport {
    /// What the test concluded.
    pub verdict: RecognitionVerdict,
    /// How similar the face was to the closest enrolled one, 0–100. Zero
    /// whenever the daemon reports no comparison: no face, no profile, a
    /// failed liveness check.
    pub similarity_percent: u32,
    /// The similarity a login accepts from, 0–100.
    pub accept_from_percent: u32,
    /// Whether the liveness check passed.
    pub liveness: LivenessCheck,
}

impl RecognitionReport {
    /// A report from the four values on the wire. An error for a verdict or
    /// liveness word this build does not know and for a percentage over 100,
    /// so that nothing downstream has to decide what an unknown reply means.
    pub fn from_wire(
        verdict: &str,
        similarity: u32,
        accept_from: u32,
        liveness: &str,
    ) -> ManagerResult<Self> {
        let malformed = |what: &str| ManagerError::Transport(format!("Recognize: {what}"));
        let verdict =
            RecognitionVerdict::from_wire(verdict).ok_or_else(|| malformed("unknown verdict"))?;
        let liveness =
            LivenessCheck::from_wire(liveness).ok_or_else(|| malformed("unknown liveness"))?;
        if similarity > 100 || accept_from > 100 {
            return Err(malformed("a percentage over 100"));
        }
        Ok(Self {
            verdict,
            similarity_percent: similarity,
            accept_from_percent: accept_from,
            liveness,
        })
    }
}

impl fmt::Debug for RecognitionReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecognitionReport")
            .field("verdict", &self.verdict)
            .field("liveness", &self.liveness)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// All ways a manager call can fail that the UI must distinguish. These map
/// 1:1 to the D-Bus error names the service raises (see
/// `namtor-daemon::manager::contract::error` and `error_v2`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManagerError {
    /// `org.namtor.Error.Denied` — polkit refused the action.
    #[error("denied: {0}")]
    Denied(String),
    /// `org.namtor.Error.Challenge` — polkit requires interactive auth.
    #[error("challenge: {0}")]
    Challenge(String),
    /// `org.namtor.Error.NotFound` — profile or session id unknown.
    #[error("not found: {0}")]
    NotFound(String),
    /// `org.namtor.Error.Exists` — duplicate profile name.
    #[error("exists: {0}")]
    Exists(String),
    /// `org.namtor.Error.SessionNotFound` — enrollment session id unknown.
    #[error("session not found: {0}")]
    SessionNotFound(String),
    /// `org.namtor.Error.SessionBusy` — target uid already has a session.
    #[error("session busy: {0}")]
    SessionBusy(String),
    /// `org.namtor.Error.State` — daemon in a state that rejects the call.
    #[error("state: {0}")]
    State(String),
    /// `org.namtor.Error.IncompatibleVersion` — version negotiation failed.
    #[error("incompatible version: {0}")]
    IncompatibleVersion(String),
    /// `org.namtor.Error.CameraBusy` — a camera is present but another
    /// program holds it. Its own variant so the UI can show a remedy.
    #[error("camera is busy: {0}")]
    CameraBusy(String),
    /// `org.namtor.Error.UnlockUnavailable` — the manager could not be
    /// unlocked because nobody could be asked: the session has no polkit
    /// authentication agent, polkit cannot be reached or does not know the
    /// action, or the password dialog was not answered in time. The detail
    /// says which, in the daemon's words.
    ///
    /// Not a refusal, which is [`Denied`](Self::Denied). After a refusal
    /// there is a password to enter again; here no dialog came up, and
    /// asking again changes nothing until what kept it from coming up is
    /// put right.
    #[error("unlock unavailable: {0}")]
    UnlockUnavailable(String),
    /// v2: `org.namtor.Error.Unsupported` — PAM service is unsupported.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// v2: `org.namtor.Error.Rollback` — PAM edit failed and rolled back.
    #[error("rollback: {0}")]
    Rollback(String),
    /// v2: `org.namtor.Error.Conflict` — concurrent PAM edit conflict.
    #[error("conflict: {0}")]
    Conflict(String),
    /// `org.freedesktop.DBus.Error.ServiceUnknown` — the bus is reachable
    /// and has no daemon to hand the call to: nothing owns
    /// `org.namtor.Manager` and no service file lets the bus start it. A
    /// daemon that is installed but not running is *not* this; the bus
    /// starts it on the first call.
    #[error("namtor service not registered on the system bus")]
    ServiceNotRegistered,
    /// The daemon could not be reached: the bus itself is unreachable
    /// (system bus not running, access denied), the bus tried to start the
    /// daemon and could not, or the daemon went away before it answered.
    #[error("daemon unavailable: {0}")]
    DaemonUnavailable(String),
    /// Any other transport or protocol failure.
    #[error("dbus transport error: {0}")]
    Transport(String),
}

/// Result alias for manager operations.
pub type ManagerResult<T> = Result<T, ManagerError>;
