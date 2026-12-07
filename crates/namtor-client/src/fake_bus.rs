// SPDX-FileCopyrightText: 2026 Nam-tor Project
// SPDX-License-Identifier: GPL-3.0-only

//! Hermetic p2p `FakeBus` — an in-process `org.namtor.Manager` service for
//! testing [`crate::dbus_client::DbusManagerClient`] without a real D-Bus
//! daemon. No `DBUS_SESSION_BUS_ADDRESS` or system bus is touched.
//!
//! The fake can be scripted by method. A method is named as its interface
//! without `org.namtor.` and its member, for example `Manager.DeleteProfile`,
//! `Manager3.StartEnrollment` or `Access1.Unlock` (see [`FakeBus::set_delay`],
//! [`FakeBus::set_failure`] and [`FakeBus::calls`]). `PamEdit` is the
//! client's PAM editor, which in the app is pkexec rather than the bus (see
//! [`crate::pam_edit`]); every client the fake hands out edits the fake's
//! services instead.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::dbus_client::DbusManagerClient;
use crate::fake::FakeManagerClient;
use crate::pam_edit::PamEditor;
use crate::types::{
    EnrollmentProgressV3, EnrollmentReviewV3, ManagerError, ManagerResult, PamServiceCompatibility,
    PamServiceInfo, ProfileInfo, ProtectionKeyKind, ProtectionStatus, RecognitionReport,
    RecognitionVerdict, ReviewOutcome, StatusReport, API_VERSION_V3,
};

/// The object every interface of the fake is served at.
const OBJECT_PATH: &str = "/org/namtor/Manager";

/// The fake's v3 scan: one at a time, as the daemon allows one per user.
#[derive(Debug, Clone)]
struct FakeScan {
    id: String,
    /// The name it was started with, which the saved profile gets.
    name: String,
    /// False once it is stopped, by its owner or by the fake standing in for
    /// the daemon (see [`FakeBus::stop_unwatched`]).
    capturing: bool,
}

/// Mutable state behind the fake `org.namtor.Manager` service.
#[derive(Debug, Default)]
struct FakeState {
    profiles: Vec<ProfileInfo>,
    daemon_unavailable: bool,
    next_session: u32,
    /// The PAM services the fake reports, in display order.
    pam_services: Vec<PamServiceInfo>,
    /// Session id to the name it was started with. The real daemon carries
    /// the name from `StartEnrollment` through to the committed profile; a
    /// fake that named every profile the same made every rendered list and
    /// every rename assertion weaker than it looked.
    session_names: std::collections::HashMap<String, String>,
    /// The v3 session, if one has been started.
    v3_session: Option<FakeScan>,
    /// Profiles saved from v3 scans, for their ids.
    v3_commits: u32,
    /// `PollProgress` calls answered for the v3 session while it captured,
    /// reported back as the number of views seen so that every poll has
    /// something new.
    v3_polls: u32,
    /// What a recognition test finds for a user who has a profile. `None` is
    /// [`FakeManagerClient::recognised`].
    recognition: Option<ManagerResult<RecognitionReport>>,
    /// How long a recognition test takes.
    recognition_delay: Duration,
    /// Whether a caller has to unlock before it may change anything, as
    /// every caller of the daemon but root has to.
    unlock_required: bool,
    /// Whether `Unlock` has been answered with a yes since it was last
    /// required.
    unlocked: bool,
    /// Calls received, by method (see [`FakeBus::calls`]).
    calls: std::collections::HashMap<&'static str, usize>,
    /// How long a method takes before it answers.
    delays: std::collections::HashMap<&'static str, Duration>,
    /// The error a method answers with instead of doing anything.
    failures: std::collections::HashMap<&'static str, ManagerError>,
}

/// Count a call, take as long as the script says, and fail if the script
/// says so. The lock is not held while waiting.
fn enter(state: &Mutex<FakeState>, method: &'static str) -> Result<(), FakeError> {
    follow_script(state, method).map_err(FakeError::from)
}

/// [`enter`], for what is not on the bus.
fn follow_script(state: &Mutex<FakeState>, method: &'static str) -> ManagerResult<()> {
    let (delay, failure) = {
        let mut s = state.lock().expect("fake state poisoned");
        *s.calls.entry(method).or_default() += 1;
        (
            s.delays.get(method).copied(),
            s.failures.get(method).cloned(),
        )
    };
    if let Some(delay) = delay {
        std::thread::sleep(delay);
    }
    failure.map_or(Ok(()), Err)
}

/// The pkexec editor's stand-in: it switches the fake's services. It needs
/// no unlock, as pkexec asks for its own password.
struct FakePamEditor {
    state: Arc<Mutex<FakeState>>,
}

impl PamEditor for FakePamEditor {
    fn set_enabled(&self, service_id: &str, enabled: bool) -> ManagerResult<()> {
        follow_script(&self.state, "PamEdit")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        match s.pam_services.iter_mut().find(|p| p.id == service_id) {
            Some(p) if p.compatibility == PamServiceCompatibility::Unsupported => {
                Err(ManagerError::Unsupported(service_id.to_string()))
            }
            Some(p) => {
                p.enabled = enabled;
                Ok(())
            }
            None => Err(ManagerError::NotFound(service_id.to_string())),
        }
    }
}

/// [`enter`], for a method that changes something: a caller that has to
/// unlock and has not is told so, before anything else about its request, as
/// the daemon does.
fn enter_unlocked(state: &Mutex<FakeState>, method: &'static str) -> Result<(), FakeError> {
    enter(state, method)?;
    let s = state.lock().expect("fake state poisoned");
    if s.unlock_required && !s.unlocked {
        return Err(FakeError::Challenge("org.namtor.manage".into()));
    }
    Ok(())
}

/// One service of each compatibility, which is what the Authentication page
/// has to render correctly: a safe one that applies immediately, a
/// high-impact one that asks first, and an incompatible one whose switch is
/// inert.
fn default_pam_services() -> Vec<PamServiceInfo> {
    vec![
        PamServiceInfo {
            id: "gdm-password".into(),
            display_name: "GDM Password".into(),
            enabled: false,
            compatibility: PamServiceCompatibility::Risky,
            description: "Graphical login and unlock".into(),
        },
        PamServiceInfo {
            id: "polkit-1".into(),
            display_name: "System Prompts".into(),
            enabled: false,
            compatibility: PamServiceCompatibility::Safe,
            description: "Authorisation dialogs raised by desktop apps".into(),
        },
        PamServiceInfo {
            id: "sshd".into(),
            display_name: "Remote Login".into(),
            enabled: false,
            compatibility: PamServiceCompatibility::Unsupported,
            description: "Face unlock cannot serve a remote session".into(),
        },
    ]
}

/// The v2 surface, `org.namtor.Manager2`.
struct FakeManagerV2 {
    state: Arc<Mutex<FakeState>>,
}

#[zbus::interface(name = "org.namtor.Manager2")]
impl FakeManagerV2 {
    fn list_pam_services(&self) -> Result<Vec<PamServiceInfo>, FakeError> {
        enter(&self.state, "Manager2.ListPamServices")?;
        let s = self.state.lock().expect("fake state poisoned");
        if s.daemon_unavailable {
            return Err(FakeError::service_unknown());
        }
        Ok(s.pam_services.clone())
    }

    /// Refused, as the daemon refuses it: it may not write /etc/pam.d.
    fn set_pam_service_enabled(
        &self,
        _service_id: &str,
        _enabled: bool,
    ) -> Result<bool, FakeError> {
        enter(&self.state, "Manager2.SetPamServiceEnabled")?;
        Err(FakeError::State(
            "the daemon does not edit PAM services".into(),
        ))
    }

    fn get_protection_status(&self) -> Result<ProtectionStatus, FakeError> {
        enter(&self.state, "Manager2.GetProtectionStatus")?;
        Ok(ProtectionStatus {
            sealing: ProtectionKeyKind::Tpm2,
            has_tpm: true,
            warning: String::new(),
        })
    }

    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        2
    }
}

/// The error names the real daemon raises, so the client's `map_zbus_error`
/// is exercised on a real message rather than on a hand-built one. A fake
/// that raised `org.freedesktop.DBus.Error.*` instead would have every
/// method error arrive as `ManagerError::Transport`, which the CLI presents
/// as a daemon problem.
///
/// The trait is implemented by hand because the fake also has to say what
/// the bus says about a daemon that is not there, and the derive puts every
/// variant under one prefix.
#[derive(Debug, Clone)]
pub enum FakeError {
    /// `org.freedesktop.DBus.Error.ServiceUnknown`: nothing owns the
    /// daemon's name.
    ServiceUnknown(String),
    /// `org.freedesktop.DBus.Error.NoReply`: the daemon went away before it
    /// answered.
    NoReply(String),
    /// `org.freedesktop.DBus.Error.Failed`: an error this client has no
    /// meaning for.
    Failed(String),
    /// `org.namtor.Error.NotFound`.
    NotFound(String),
    /// `org.namtor.Error.Exists`.
    Exists(String),
    /// `org.namtor.Error.Unsupported`.
    Unsupported(String),
    /// `org.namtor.Error.SessionNotFound`.
    SessionNotFound(String),
    /// `org.namtor.Error.SessionBusy`.
    SessionBusy(String),
    /// `org.namtor.Error.Denied`.
    Denied(String),
    /// `org.namtor.Error.Challenge`.
    Challenge(String),
    /// `org.namtor.Error.UnlockUnavailable`.
    UnlockUnavailable(String),
    /// `org.namtor.Error.CameraBusy`.
    CameraBusy(String),
    /// `org.namtor.Error.State`.
    State(String),
    /// `org.namtor.Error.IncompatibleVersion`.
    IncompatibleVersion(String),
    /// `org.namtor.Error.Rollback`.
    Rollback(String),
    /// `org.namtor.Error.Conflict`.
    Conflict(String),
}

impl FakeError {
    /// What the bus says when nothing owns the daemon's name.
    fn service_unknown() -> Self {
        Self::ServiceUnknown("org.namtor.Manager".to_string())
    }

    /// The error's name on the wire, and what it says.
    fn parts(&self) -> (&'static str, &str) {
        match self {
            Self::ServiceUnknown(d) => ("org.freedesktop.DBus.Error.ServiceUnknown", d),
            Self::NoReply(d) => ("org.freedesktop.DBus.Error.NoReply", d),
            Self::Failed(d) => ("org.freedesktop.DBus.Error.Failed", d),
            Self::NotFound(d) => ("org.namtor.Error.NotFound", d),
            Self::Exists(d) => ("org.namtor.Error.Exists", d),
            Self::Unsupported(d) => ("org.namtor.Error.Unsupported", d),
            Self::SessionNotFound(d) => ("org.namtor.Error.SessionNotFound", d),
            Self::SessionBusy(d) => ("org.namtor.Error.SessionBusy", d),
            Self::Denied(d) => ("org.namtor.Error.Denied", d),
            Self::Challenge(d) => ("org.namtor.Error.Challenge", d),
            Self::UnlockUnavailable(d) => ("org.namtor.Error.UnlockUnavailable", d),
            Self::CameraBusy(d) => ("org.namtor.Error.CameraBusy", d),
            Self::State(d) => ("org.namtor.Error.State", d),
            Self::IncompatibleVersion(d) => ("org.namtor.Error.IncompatibleVersion", d),
            Self::Rollback(d) => ("org.namtor.Error.Rollback", d),
            Self::Conflict(d) => ("org.namtor.Error.Conflict", d),
        }
    }
}

impl zbus::DBusError for FakeError {
    fn create_reply(
        &self,
        call: &zbus::message::Header<'_>,
    ) -> zbus::Result<zbus::message::Message> {
        let (name, detail) = self.parts();
        zbus::message::Message::error(call, name)?.build(&(detail,))
    }

    fn name(&self) -> zbus::names::ErrorName<'_> {
        zbus::names::ErrorName::from_static_str_unchecked(self.parts().0)
    }

    fn description(&self) -> Option<&str> {
        Some(self.parts().1)
    }
}

impl std::fmt::Display for FakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, detail) = self.parts();
        write!(f, "{name}: {detail}")
    }
}

impl std::error::Error for FakeError {}

/// The error on the wire that the client reads back as `err`: the daemon's
/// own name for each of its errors, and the bus's names for a daemon that is
/// not there.
impl From<ManagerError> for FakeError {
    fn from(err: ManagerError) -> Self {
        match err {
            ManagerError::Denied(d) => Self::Denied(d),
            ManagerError::Challenge(d) => Self::Challenge(d),
            ManagerError::NotFound(d) => Self::NotFound(d),
            ManagerError::Exists(d) => Self::Exists(d),
            ManagerError::SessionNotFound(d) => Self::SessionNotFound(d),
            ManagerError::SessionBusy(d) => Self::SessionBusy(d),
            ManagerError::State(d) => Self::State(d),
            ManagerError::IncompatibleVersion(d) => Self::IncompatibleVersion(d),
            ManagerError::CameraBusy(d) => Self::CameraBusy(d),
            ManagerError::UnlockUnavailable(d) => Self::UnlockUnavailable(d),
            ManagerError::Unsupported(d) => Self::Unsupported(d),
            ManagerError::Rollback(d) => Self::Rollback(d),
            ManagerError::Conflict(d) => Self::Conflict(d),
            ManagerError::ServiceNotRegistered => Self::service_unknown(),
            ManagerError::DaemonUnavailable(d) => Self::NoReply(d),
            ManagerError::Transport(d) => Self::Failed(d),
        }
    }
}

/// The v3 surface, `org.namtor.Manager3`: one scan that can be started,
/// polled, stopped, reviewed, resumed, saved and cancelled.
struct FakeManagerV3 {
    state: Arc<Mutex<FakeState>>,
}

impl FakeManagerV3 {
    /// Whether `session` is the fake's v3 session and, if so, whether it is
    /// capturing.
    fn capturing(state: &FakeState, session: &str) -> Result<bool, FakeError> {
        match &state.v3_session {
            Some(scan) if scan.id == session => Ok(scan.capturing),
            _ => Err(FakeError::SessionNotFound(session.to_string())),
        }
    }

    /// Stop or continue the capture of `session`.
    fn set_capturing(
        state: &mut FakeState,
        session: &str,
        capturing: bool,
    ) -> Result<(), FakeError> {
        match state.v3_session.as_mut() {
            Some(scan) if scan.id == session => {
                scan.capturing = capturing;
                Ok(())
            }
            _ => Err(FakeError::SessionNotFound(session.to_string())),
        }
    }

    /// A stopped session, or the daemon's refusal of one that is not.
    fn stopped(state: &FakeState, session: &str) -> Result<FakeScan, FakeError> {
        match &state.v3_session {
            Some(scan) if scan.id == session && !scan.capturing => Ok(scan.clone()),
            Some(scan) if scan.id == session => Err(FakeError::State(
                "the enrollment is still capturing".to_string(),
            )),
            _ => Err(FakeError::SessionNotFound(session.to_string())),
        }
    }
}

#[zbus::interface(name = "org.namtor.Manager3")]
impl FakeManagerV3 {
    fn start_enrollment(&self, _uid: u32, name: &str) -> Result<String, FakeError> {
        enter_unlocked(&self.state, "Manager3.StartEnrollment")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        s.next_session = s.next_session.wrapping_add(1);
        let session = format!("sess3-{name}-{}", s.next_session);
        s.v3_session = Some(FakeScan {
            id: session.clone(),
            name: name.to_string(),
            capturing: true,
        });
        s.v3_polls = 0;
        Ok(session)
    }

    fn stop_enrollment(&self, session: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager3.StopEnrollment")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        Self::set_capturing(&mut s, session, false)
    }

    /// Takes a stopped capture up again. Resuming one that is capturing is
    /// not an error, as with the daemon.
    fn resume_enrollment(&self, session: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager3.ResumeEnrollment")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        Self::set_capturing(&mut s, session, true)
    }

    fn review_enrollment(&self, session: &str) -> Result<EnrollmentReviewV3, FakeError> {
        enter_unlocked(&self.state, "Manager3.ReviewEnrollment")?;
        let s = self.state.lock().expect("fake state poisoned");
        Self::stopped(&s, session)?;
        Ok(EnrollmentReviewV3 {
            session: session.to_string(),
            ready_to_save: true,
            quality_percent: 85,
            diversity_percent: 75,
            frames_accepted: s.v3_polls,
            guidance: "looking_good".into(),
        })
    }

    /// Saves the stopped scan under the name it was started with and ends
    /// the session. The id has the shape the daemon gives one.
    fn commit_profile(&self, session: &str) -> Result<String, FakeError> {
        enter_unlocked(&self.state, "Manager3.CommitProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        let scan = Self::stopped(&s, session)?;
        s.v3_commits = s.v3_commits.wrapping_add(1);
        let id = format!("profile-{:08x}", s.v3_commits.wrapping_mul(0x9e37_79b9));
        s.profiles.push(ProfileInfo {
            id: id.clone(),
            name: scan.name,
            enabled: true,
            created: 1,
            last_used: 0,
        });
        s.v3_session = None;
        Ok(id)
    }

    fn cancel_enrollment(&self, session: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager3.CancelEnrollment")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        Self::capturing(&s, session)?;
        s.v3_session = None;
        Ok(())
    }

    /// A session that is capturing has something new at every poll. One that
    /// is stopped says so at every poll, with its last numbers, whoever
    /// stopped it (issue #57).
    #[zbus(out_args("has_progress", "progress"))]
    fn poll_progress(&self, session: &str) -> Result<(bool, EnrollmentProgressV3), FakeError> {
        enter_unlocked(&self.state, "Manager3.PollProgress")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        let capturing = Self::capturing(&s, session)?;
        if capturing {
            s.v3_polls += 1;
        }
        let seen = s.v3_polls;
        let phase = if capturing { "capturing" } else { "stopped" };
        Ok((
            true,
            EnrollmentProgressV3 {
                session: session.to_string(),
                phase: phase.into(),
                quality_percent: 60,
                diversity_percent: 30,
                frames_seen: seen,
                frames_accepted: seen,
                frames_rejected: 0,
                quality_bucket: 1,
                guidance: "capturing".into(),
            },
        ))
    }

    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        API_VERSION_V3
    }
}

/// `org.namtor.Preview1`: [`FakeManagerClient::synthetic_preview`] while the
/// v3 session is capturing, the empty reply when it is not.
///
/// A p2p pair has no bus daemon and so no caller names: this fake answers
/// whoever asks. That the daemon answers the session's owner only is tested
/// in the daemon, on a real bus.
struct FakePreview {
    state: Arc<Mutex<FakeState>>,
    requests: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.namtor.Preview1")]
impl FakePreview {
    #[zbus(out_args("width", "height", "pixels"))]
    fn get_frame(&self, session: &str) -> Result<(u32, u32, Vec<u8>), FakeError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        enter_unlocked(&self.state, "Preview1.GetFrame")?;
        let s = self.state.lock().expect("fake state poisoned");
        if FakeManagerV3::capturing(&s, session)? {
            let frame = FakeManagerClient::synthetic_preview();
            Ok((frame.width, frame.height, frame.pixels))
        } else {
            Ok((0, 0, Vec::new()))
        }
    }
}

/// `org.namtor.Test1`: the scripted answer (see [`FakeBus::set_recognition`])
/// after the scripted delay, or "no profile" while nothing is enrolled.
///
/// Like [`FakePreview`], it answers whoever asks: who may run a test is the
/// daemon's rule and is tested there. It sleeps on the fake's one executor
/// thread, so the fake answers nothing else while a test "runs"; the daemon
/// runs its test on a thread of its own.
struct FakeTest {
    state: Arc<Mutex<FakeState>>,
    requests: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.namtor.Test1")]
impl FakeTest {
    #[zbus(out_args("verdict", "similarity", "accept_from", "liveness"))]
    fn recognize(&self, _uid: u32) -> Result<(String, u32, u32, String), FakeError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        enter_unlocked(&self.state, "Test1.Recognize")?;
        let (script, delay, enrolled) = {
            let s = self.state.lock().expect("fake state poisoned");
            (
                s.recognition.clone(),
                s.recognition_delay,
                !s.profiles.is_empty(),
            )
        };
        std::thread::sleep(delay);

        let accept_from = FakeManagerClient::recognised().accept_from_percent;
        let report = if enrolled {
            script
                .unwrap_or_else(|| Ok(FakeManagerClient::recognised()))
                .map_err(|e| match e {
                    ManagerError::Denied(_)
                    | ManagerError::Challenge(_)
                    | ManagerError::CameraBusy(_)
                    | ManagerError::State(_) => FakeError::from(e),
                    other => FakeError::State(other.to_string()),
                })?
        } else {
            RecognitionReport {
                verdict: RecognitionVerdict::NoProfile,
                similarity_percent: 0,
                accept_from_percent: accept_from,
                liveness: crate::types::LivenessCheck::NotChecked,
            }
        };
        Ok((
            report.verdict.as_str().to_string(),
            report.similarity_percent,
            report.accept_from_percent,
            report.liveness.as_str().to_string(),
        ))
    }
}

/// `org.namtor.Access1`: a yes, unless the script says otherwise (see
/// [`FakeBus::set_unlock`]), after the time the person takes to answer the
/// dialog (see [`FakeBus::set_delay`]).
///
/// It sleeps on the fake's one executor thread: the fake answers nothing
/// else while its "dialog" is up. The daemon waits for the dialog on a thread
/// of its own.
struct FakeAccess {
    state: Arc<Mutex<FakeState>>,
}

#[zbus::interface(name = "org.namtor.Access1")]
impl FakeAccess {
    fn unlock(&self) -> Result<(), FakeError> {
        enter(&self.state, "Access1.Unlock")?;
        self.state.lock().expect("fake state poisoned").unlocked = true;
        Ok(())
    }
}

/// The zbus interface implementation for the v1 `org.namtor.Manager` surface.
struct FakeManagerV1 {
    state: Arc<Mutex<FakeState>>,
}

#[zbus::interface(name = "org.namtor.Manager")]
impl FakeManagerV1 {
    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, FakeError> {
        enter(&self.state, "Manager.ListProfiles")?;
        let s = self.state.lock().expect("fake state poisoned");
        if s.daemon_unavailable {
            return Err(FakeError::service_unknown());
        }
        Ok(s.profiles.clone())
    }

    fn start_enrollment(&self, _uid: u32, name: &str) -> Result<String, FakeError> {
        enter_unlocked(&self.state, "Manager.StartEnrollment")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        s.next_session = s.next_session.wrapping_add(1);
        let session = format!("sess-{name}-{}", s.next_session);
        s.session_names.insert(session.clone(), name.to_string());
        Ok(session)
    }

    fn cancel_enrollment(&self, _session: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.CancelEnrollment")
    }

    fn commit_profile(&self, session: &str) -> Result<String, FakeError> {
        enter_unlocked(&self.state, "Manager.CommitProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        let id = format!("p{}", s.profiles.len() + 1);
        let name = s
            .session_names
            .remove(session)
            .unwrap_or_else(|| "Alice".to_string());
        s.profiles.push(ProfileInfo {
            id: id.clone(),
            name,
            enabled: true,
            created: 1,
            last_used: 0,
        });
        Ok(id)
    }

    fn rename_profile(&self, _uid: u32, id: &str, new_name: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.RenameProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        for p in s.profiles.iter_mut() {
            if p.id == id {
                p.name = new_name.to_string();
            }
        }
        Ok(())
    }

    fn enable_profile(&self, _uid: u32, id: &str, enabled: bool) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.EnableProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        for p in s.profiles.iter_mut() {
            if p.id == id {
                p.enabled = enabled;
            }
        }
        Ok(())
    }

    fn delete_profile(&self, _uid: u32, id: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.DeleteProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        s.profiles.retain(|p| p.id != id);
        Ok(())
    }

    fn review_profile(&self, _uid: u32, id: &str) -> Result<ReviewOutcome, FakeError> {
        enter(&self.state, "Manager.ReviewProfile")?;
        let s = self.state.lock().expect("fake state poisoned");
        match s.profiles.iter().find(|p| p.id == id) {
            Some(p) => Ok(ReviewOutcome {
                profile_id: p.id.clone(),
                needs_reenroll: false,
                quality: crate::types::QualityLabel::High,
            }),
            None => Err(FakeError::NotFound(id.to_string())),
        }
    }

    fn merge_profiles(&self, _uid: u32, src: &str, dst: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.MergeProfiles")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        if !s.profiles.iter().any(|p| p.id == dst) {
            return Err(FakeError::NotFound(dst.to_string()));
        }
        s.profiles.retain(|p| p.id != src);
        Ok(())
    }

    fn replace_profile(&self, _uid: u32, id: &str, name: &str) -> Result<(), FakeError> {
        enter_unlocked(&self.state, "Manager.ReplaceProfile")?;
        let mut s = self.state.lock().expect("fake state poisoned");
        match s.profiles.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.name = name.to_string();
                Ok(())
            }
            None => Err(FakeError::NotFound(id.to_string())),
        }
    }

    fn get_status(&self) -> Result<StatusReport, FakeError> {
        enter(&self.state, "Manager.GetStatus")?;
        let s = self.state.lock().expect("fake state poisoned");
        Ok(StatusReport {
            api_version: 1,
            profiles: s.profiles.clone(),
            emitter_armed: false,
        })
    }

    #[zbus(property)]
    fn api_version(&self) -> zbus::fdo::Result<u32> {
        Ok(1)
    }
}

/// A live p2p fake bus: owns the server connection and a ready-to-use
/// [`DbusManagerClient`] wired to the client side of the socket pair.
pub struct FakeBus {
    /// Server-side connection; kept alive so the service stays up.
    pub server: zbus::Connection,
    /// A `DbusManagerClient` wired to the client side of the p2p pair.
    pub client: DbusManagerClient,
    /// The client-side connection, kept so a test can build a second client
    /// on the same bus and read back what the first one wrote. `client` is
    /// usually moved into whatever is under test.
    client_conn: zbus::blocking::Connection,
    /// How many `Preview1.GetFrame` calls the fake has answered.
    preview_requests: Arc<AtomicUsize>,
    /// How many `Test1.Recognize` calls the fake has been sent.
    recognition_requests: Arc<AtomicUsize>,
    /// The service's state, kept so a test can script it.
    state: Arc<Mutex<FakeState>>,
}

impl FakeBus {
    /// A second client on the same connection. Lets a test observe the effect
    /// of a call made by the client it handed to the code under test.
    pub fn observer(&self) -> DbusManagerClient {
        self.with_editor(DbusManagerClient::from_connection(self.client_conn.clone()))
    }

    fn with_editor(&self, client: DbusManagerClient) -> DbusManagerClient {
        client.with_pam_editor(FakePamEditor {
            state: Arc::clone(&self.state),
        })
    }

    /// What an app does to reach the daemon, against this fake: a client on
    /// the fake's connection, after the same handshake
    /// [`DbusManagerClient::connect`] runs. Can be called from any thread,
    /// any number of times.
    pub fn connector(
        &self,
    ) -> impl Fn() -> ManagerResult<DbusManagerClient> + Send + Sync + 'static {
        let conn = self.client_conn.clone();
        let state = Arc::clone(&self.state);
        move || {
            DbusManagerClient::connect_over(conn.clone()).map(|client| {
                client.with_pam_editor(FakePamEditor {
                    state: Arc::clone(&state),
                })
            })
        }
    }

    /// A counter of the `Preview1.GetFrame` calls answered so far. Whether a
    /// timer is still asking for the camera preview is only observable as
    /// this number going up, or not.
    pub fn preview_requests(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.preview_requests)
    }

    /// A counter of the `Test1.Recognize` calls received so far, counted
    /// when a call arrives rather than when it is answered.
    pub fn recognition_requests(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.recognition_requests)
    }

    /// Script what the next recognition tests find for a user who has a
    /// profile: a report, or the error the daemon would have raised.
    pub fn set_recognition(&self, result: ManagerResult<RecognitionReport>) {
        self.state.lock().expect("fake state poisoned").recognition = Some(result);
    }

    /// Make recognition tests take this long, as a real one takes seconds.
    pub fn set_recognition_delay(&self, delay: Duration) {
        let mut state = self.state.lock().expect("fake state poisoned");
        state.recognition_delay = delay;
    }

    /// How many calls of `method` the fake has received, counted when a call
    /// arrives rather than when it is answered. See the module docs for how
    /// a method is named.
    pub fn calls(&self, method: &str) -> usize {
        let state = self.state.lock().expect("fake state poisoned");
        state.calls.get(method).copied().unwrap_or(0)
    }

    /// Make `method` take this long before it answers, from now on. The fake
    /// has one executor thread and answers nothing else meanwhile, like a
    /// daemon that is busy.
    pub fn set_delay(&self, method: &'static str, delay: Duration) {
        let mut state = self.state.lock().expect("fake state poisoned");
        if delay.is_zero() {
            state.delays.remove(method);
        } else {
            state.delays.insert(method, delay);
        }
    }

    /// Make `method` answer with `error` and do nothing, from now on, or
    /// behave again with `None`.
    pub fn set_failure(&self, method: &'static str, error: Option<ManagerError>) {
        let mut state = self.state.lock().expect("fake state poisoned");
        match error {
            Some(error) => state.failures.insert(method, error),
            None => state.failures.remove(method),
        };
    }

    /// From now on a caller has to unlock before it may change anything, as
    /// every caller of the daemon but root has to: until `Unlock` is answered
    /// with a yes, every method that changes something answers
    /// [`ManagerError::Challenge`].
    ///
    /// Called again later it is what a restart of the daemon does to a window
    /// that had unlocked: the unlock is forgotten.
    pub fn require_unlock(&self) {
        let mut state = self.state.lock().expect("fake state poisoned");
        state.unlock_required = true;
        state.unlocked = false;
    }

    /// What `Unlock` answers from now on: a yes, or the error the daemon
    /// would have raised.
    pub fn set_unlock(&self, answer: ManagerResult<()>) {
        self.set_failure("Access1.Unlock", answer.err());
    }

    /// Whether the fake's caller has unlocked and not been locked out since.
    pub fn is_unlocked(&self) -> bool {
        self.state.lock().expect("fake state poisoned").unlocked
    }

    /// Stop serving `org.namtor.Access1`, as a daemon from before 0.4.0 does
    /// not have it.
    pub fn remove_access(&self) -> Result<(), zbus::Error> {
        zbus::block_on(
            self.server
                .object_server()
                .remove::<FakeAccess, _>(OBJECT_PATH),
        )
        .map(|_removed| ())
    }

    /// Stop the capture of the v3 scan as the daemon stops one nobody has
    /// asked about for a while (issue #57). The scan's owner finds out at its
    /// next `PollProgress`, which says `stopped`.
    pub fn stop_unwatched(&self) {
        let mut state = self.state.lock().expect("fake state poisoned");
        if let Some(scan) = state.v3_session.as_mut() {
            scan.capturing = false;
        }
    }

    /// Spawn a fresh in-process fake bus. No real D-Bus daemon required.
    ///
    /// The server connection is built on a background thread so its handshake
    /// can proceed concurrently with the client's handshake on this thread.
    /// Both sides of a p2p pair must be built simultaneously — building one
    /// before the other deadlocks the SASL handshake.
    pub fn spawn() -> Result<Self, zbus::Error> {
        Self::spawn_inner(None)
    }

    /// [`Self::spawn`], with a client connection that gives up on a call
    /// after `timeout`, as the connection [`DbusManagerClient::connect`]
    /// makes gives up after
    /// [`METHOD_TIMEOUT`](crate::dbus_client::METHOD_TIMEOUT).
    pub fn spawn_with_method_timeout(timeout: Duration) -> Result<Self, zbus::Error> {
        Self::spawn_inner(Some(timeout))
    }

    fn spawn_inner(method_timeout: Option<Duration>) -> Result<Self, zbus::Error> {
        let (a, b) = UnixStream::pair().map_err(|e| zbus::Error::Failure(e.to_string()))?;
        let state = Arc::new(Mutex::new(FakeState {
            pam_services: default_pam_services(),
            ..FakeState::default()
        }));
        let guid = zbus::Guid::generate();
        let preview_requests = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&preview_requests);
        let recognition_requests = Arc::new(AtomicUsize::new(0));
        let tests_requested = Arc::clone(&recognition_requests);
        let state_for_server = Arc::clone(&state);

        let (tx, rx) = std::sync::mpsc::channel::<Result<zbus::Connection, zbus::Error>>();
        std::thread::Builder::new()
            .name("fake_bus_server".into())
            .spawn(move || {
                let state = state_for_server;
                let result = zbus::block_on(async {
                    zbus::connection::Builder::unix_stream(a)
                        .server(guid)
                        .map_err(|e| zbus::Error::Failure(e.to_string()))?
                        .p2p()
                        .serve_at(
                            OBJECT_PATH,
                            FakeManagerV1 {
                                state: Arc::clone(&state),
                            },
                        )?
                        .serve_at(
                            OBJECT_PATH,
                            FakeManagerV2 {
                                state: Arc::clone(&state),
                            },
                        )?
                        .serve_at(
                            OBJECT_PATH,
                            FakeManagerV3 {
                                state: Arc::clone(&state),
                            },
                        )?
                        .serve_at(
                            OBJECT_PATH,
                            FakePreview {
                                state: Arc::clone(&state),
                                requests,
                            },
                        )?
                        .serve_at(
                            OBJECT_PATH,
                            FakeAccess {
                                state: Arc::clone(&state),
                            },
                        )?
                        .serve_at(
                            OBJECT_PATH,
                            FakeTest {
                                state,
                                requests: tests_requested,
                            },
                        )?
                        .build()
                        .await
                });
                let _ = tx.send(result);
            })
            .map_err(|e| zbus::Error::Failure(e.to_string()))?;

        let mut client_builder = zbus::blocking::connection::Builder::unix_stream(b).p2p();
        if let Some(timeout) = method_timeout {
            client_builder = client_builder.method_timeout(timeout);
        }
        let client_conn = client_builder.build()?;

        let server = rx
            .recv()
            .map_err(|e| zbus::Error::Failure(e.to_string()))??;
        let client = DbusManagerClient::from_connection(client_conn.clone()).with_pam_editor(
            FakePamEditor {
                state: Arc::clone(&state),
            },
        );
        Ok(Self {
            server,
            client,
            client_conn,
            preview_requests,
            recognition_requests,
            state,
        })
    }
}
