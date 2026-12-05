// SPDX-License-Identifier: GPL-3.0-only
//! v2 `org.namtor.Manager2` D-Bus service (spec §9.1, plan task 11).
//!
//! PAM service inventory and toggle operations over the system bus.
//! Polkit `org.namtor.configure-pam` gates every mutating operation.
//! Forged service IDs are rejected by the transactional editor's
//! `validate_service_id`. Vanished senders fail closed (empty bus_name
//! -> Denied). No biometric material crosses this surface — asserted by
//! the privacy scan in [`crate::manager::contract`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use namtor_pam_config::{
    classify_service, disable_service, enable_service, scan_pamd, EditError, EditOptions,
    PamServiceCompatibility as PcmCompat, PamServiceInfo as PcmInfo,
};

use std::collections::HashMap;

use namtor_capture::source::CaptureSource;

use crate::daemon::CaptureFactory;
use crate::dbus::{
    action, ApiError, AuthzDecision, NobodyToAsk, PeerIdentity, PolkitAuthority, UnlockAnswer,
};
use crate::manager::contract::{
    EnrollmentProgressV3, EnrollmentReviewV3, PamServiceCompatibility, PamServiceInfo,
    PollProgressReply, ProtectionStatus,
};
use crate::manager::observation::GuidanceProgress;
use crate::manager::session::{
    CapturePhase, EmbedSource, EnrollmentCapture, PreviewFrame, PreviewSlot, ReviewSnapshot,
};
use crate::manager::store::ProfileStore;
use crate::manager::worker::{
    EventReceiver, SendError, SystemWorkerClock, WorkerCommand, WorkerEvent, WorkerRegistry,
    WorkerStatus, UNWATCHED_LIMIT,
};
use crate::recognition_test::{RecognitionOutcome, RecognitionTestError, RecognitionTester};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// v2 API-level error. Maps to [`Manager2DBusError`] at the D-Bus boundary.
#[derive(Debug, thiserror::Error)]
pub enum PamApiError {
    #[error("denied: {action}")]
    Denied { action: String },
    #[error("challenge: {0}")]
    Challenge(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("rollback: {0}")]
    Rollback(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("state: {0}")]
    State(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// v2 D-Bus wire error. Variants map to frozen `org.namtor.Error.*` names
/// (see [`contract::error`] and [`contract::error_v2`]).
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.namtor.Error")]
pub enum Manager2DBusError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Denied(String),
    Challenge(String),
    NotFound(String),
    State(String),
    Unsupported(String),
    Rollback(String),
    Conflict(String),
}

impl From<PamApiError> for Manager2DBusError {
    fn from(e: PamApiError) -> Self {
        match e {
            PamApiError::Denied { action } => Self::Denied(action),
            PamApiError::Challenge(a) => Self::Challenge(a),
            PamApiError::NotFound(s) => Self::NotFound(s),
            PamApiError::Unsupported(s) => Self::Unsupported(s),
            PamApiError::Rollback(s) => Self::Rollback(s),
            PamApiError::Conflict(s) => Self::Conflict(s),
            PamApiError::State(s) => Self::State(s),
            PamApiError::Io(e) => Self::State(e.to_string()),
        }
    }
}

impl From<crate::dbus::ManagerDBusError> for Manager2DBusError {
    fn from(e: crate::dbus::ManagerDBusError) -> Self {
        match e {
            crate::dbus::ManagerDBusError::ZBus(e) => Self::ZBus(e),
            crate::dbus::ManagerDBusError::Denied(s) => Self::Denied(s),
            crate::dbus::ManagerDBusError::Challenge(s) => Self::Challenge(s),
            crate::dbus::ManagerDBusError::NotFound(s) => Self::NotFound(s),
            crate::dbus::ManagerDBusError::State(s) => Self::State(s),
            other => Self::State(other.to_string()),
        }
    }
}

/// v2 signals emitted by the `org.namtor.Manager2` interface.
#[derive(Debug, Clone, PartialEq)]
pub enum PamSignal {
    PamServicesChanged(Vec<PamServiceInfo>),
    ProtectionStatusChanged(ProtectionStatus),
}

/// v2 D-Bus-exposed PAM management API. Method names mirror the frozen
/// v2 contract in [`contract::method_v2`] 1:1.
pub trait PamApi {
    fn list_pam_services(&self, peer: &PeerIdentity) -> Result<Vec<PamServiceInfo>, PamApiError>;
    fn set_pam_service_enabled(
        &self,
        peer: &PeerIdentity,
        service_id: &str,
        enabled: bool,
    ) -> Result<bool, PamApiError>;
    fn get_protection_status(&self, peer: &PeerIdentity) -> Result<ProtectionStatus, PamApiError>;
}

/// Reference `org.namtor.Manager2` service backed by the transactional
/// PAM editor and the encrypted template store.
pub struct Manager2Service<P: PolkitAuthority> {
    polkit: P,
    store: Arc<dyn ProfileStore>,
    pamd_root: PathBuf,
    registry_root: PathBuf,
    module_root: PathBuf,
    signals: Mutex<Vec<PamSignal>>,
}

impl<P: PolkitAuthority> Manager2Service<P> {
    pub fn new(
        polkit: P,
        store: Arc<dyn ProfileStore>,
        pamd_root: PathBuf,
        registry_root: PathBuf,
    ) -> Self {
        Self {
            polkit,
            store,
            pamd_root,
            registry_root,
            module_root: PathBuf::from("/"),
            signals: Mutex::new(Vec::new()),
        }
    }

    /// Point the `pam_namtor.so` preflight at a staging root instead of `/`.
    /// Production uses `/`; only tests and staged installs move it.
    pub fn with_module_root(mut self, root: PathBuf) -> Self {
        self.module_root = root;
        self
    }

    fn authz(&self, action_id: &str, peer: &PeerIdentity) -> Result<(), PamApiError> {
        match self.polkit.check(action_id, peer, 0) {
            AuthzDecision::Allowed => Ok(()),
            AuthzDecision::Challenge => Err(PamApiError::Challenge(action_id.into())),
            AuthzDecision::Denied => Err(PamApiError::Denied {
                action: action_id.into(),
            }),
        }
    }

    pub fn drain_signals(&self) -> Vec<PamSignal> {
        std::mem::take(&mut *lock(&self.signals))
    }

    fn edit_options(&self) -> EditOptions {
        EditOptions::new(self.pamd_root.clone(), self.registry_root.clone())
            .with_module_root(self.module_root.clone())
    }

    fn push_pam_services_changed(&self) {
        let services = self.scan_services();
        lock(&self.signals).push(PamSignal::PamServicesChanged(services));
    }

    fn scan_services(&self) -> Vec<PamServiceInfo> {
        let scanned = match scan_pamd(&self.pamd_root) {
            Ok(files) => files,
            Err(_) => return Vec::new(),
        };
        scanned
            .into_iter()
            .filter_map(|f| {
                classify_service(&f.id, &f.path, &self.pamd_root)
                    .ok()
                    .map(pcm_to_contract_info)
            })
            .collect()
    }
}

impl<P: PolkitAuthority> PamApi for Manager2Service<P> {
    fn list_pam_services(&self, _peer: &PeerIdentity) -> Result<Vec<PamServiceInfo>, PamApiError> {
        Ok(self.scan_services())
    }

    fn set_pam_service_enabled(
        &self,
        peer: &PeerIdentity,
        service_id: &str,
        enabled: bool,
    ) -> Result<bool, PamApiError> {
        self.authz(action::CONFIGURE_PAM, peer)?;
        let opts = self.edit_options();
        let outcome = if enabled {
            enable_service(service_id, &opts)
        } else {
            disable_service(service_id, &opts)
        };
        match outcome {
            Ok(_) => {
                self.push_pam_services_changed();
                Ok(true)
            }
            Err(e) => Err(map_edit_error(e)),
        }
    }

    fn get_protection_status(&self, _peer: &PeerIdentity) -> Result<ProtectionStatus, PamApiError> {
        Ok(self.store.protection_status())
    }
}

fn pcm_to_contract_info(info: PcmInfo) -> PamServiceInfo {
    PamServiceInfo {
        id: info.id,
        display_name: info.label,
        enabled: info.enabled,
        compatibility: pcm_to_contract_compat(info.compatibility),
        description: info.reason,
    }
}

fn pcm_to_contract_compat(c: PcmCompat) -> PamServiceCompatibility {
    match c {
        PcmCompat::Safe => PamServiceCompatibility::Safe,
        PcmCompat::Unsupported => PamServiceCompatibility::Unsupported,
        PcmCompat::Risky => PamServiceCompatibility::Risky,
    }
}

/// Map a transactional-editor [`EditError`] to a v2 [`PamApiError`].
/// Forged IDs -> `Unsupported`; stale external edits -> `Conflict`;
/// checksum/crash failures -> `Rollback`; unsafe stack shapes ->
/// `Unsupported`; I/O and registry failures -> `State`.
fn map_edit_error(e: EditError) -> PamApiError {
    match e {
        EditError::InvalidServiceId(s) => {
            PamApiError::Unsupported(format!("invalid service id: {s}"))
        }
        EditError::SymlinkRejected(s) => PamApiError::Unsupported(format!("symlink rejected: {s}")),
        EditError::TargetMissing(s) => PamApiError::NotFound(s),
        EditError::NoAuthLines(_)
        | EditError::NoPasswordFallback(_)
        | EditError::DenyBeforeBlock(_)
        | EditError::DenyBeforePassword(_)
        | EditError::UnsafeControlField(_)
        | EditError::ModuleNotFound => PamApiError::Unsupported(e.to_string()),
        EditError::BackupChecksumMismatch(s) => PamApiError::Rollback(s),
        EditError::StaleEdit(s) => PamApiError::Conflict(s),
        EditError::CrashInjected(s) => PamApiError::Rollback(s),
        EditError::Io(s) => PamApiError::State(format!("io: {s}")),
        EditError::Registry(s) => PamApiError::State(format!("registry: {s}")),
    }
}

// ---------------------------------------------------------------------------
// v3 interface: org.namtor.Manager3
// ---------------------------------------------------------------------------

/// v3 D-Bus wire error.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.namtor.Error")]
pub enum Manager3DBusError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Denied(String),
    Challenge(String),
    NotFound(String),
    State(String),
    SessionBusy(String),
    SessionNotFound(String),
    IncompatibleVersion(String),
    /// A camera is present but another program holds it. Its own wire name so
    /// clients can offer a remedy without parsing English out of a State
    /// error.
    CameraBusy(String),
    /// `Unlock` could not ask anybody: no authentication agent, no polkit,
    /// or no answer in time. Its own wire name
    /// ([`contract::error_access::UNLOCK_UNAVAILABLE`](crate::manager::contract::error_access::UNLOCK_UNAVAILABLE))
    /// so that a client does not take it for a user who said no, which is
    /// `Denied`.
    UnlockUnavailable(String),
}

/// v3 API-level error.
#[derive(Debug, thiserror::Error)]
pub enum Manager3ApiError {
    #[error("denied: {action}")]
    Denied { action: String },
    #[error("challenge: {0}")]
    Challenge(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("state: {0}")]
    State(String),
    #[error("session busy: uid {0}")]
    SessionBusy(u32),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("incompatible version: requested {requested}, supported {supported}")]
    IncompatibleVersion { requested: u32, supported: u32 },
    #[error("camera is busy: {0}")]
    CameraBusy(String),
    #[error("unlock unavailable: {0}")]
    UnlockUnavailable(String),
}

impl From<Manager3ApiError> for Manager3DBusError {
    fn from(e: Manager3ApiError) -> Self {
        match e {
            Manager3ApiError::Denied { action } => Self::Denied(action),
            Manager3ApiError::Challenge(a) => Self::Challenge(a),
            Manager3ApiError::NotFound(s) => Self::NotFound(s),
            Manager3ApiError::State(s) => Self::State(s),
            Manager3ApiError::SessionBusy(u) => Self::SessionBusy(format!("uid {u}")),
            Manager3ApiError::SessionNotFound(s) => Self::SessionNotFound(s),
            Manager3ApiError::IncompatibleVersion {
                requested,
                supported,
            } => Self::IncompatibleVersion(format!("requested {requested}, supported {supported}")),
            Manager3ApiError::CameraBusy(s) => Self::CameraBusy(s),
            Manager3ApiError::UnlockUnavailable(s) => Self::UnlockUnavailable(s),
        }
    }
}

impl From<crate::dbus::ApiError> for Manager3ApiError {
    fn from(e: crate::dbus::ApiError) -> Self {
        match e {
            crate::dbus::ApiError::Denied { action } => Self::Denied { action },
            crate::dbus::ApiError::Challenge(a) => Self::Challenge(a),
            crate::dbus::ApiError::NotFound(s) => Self::NotFound(s),
            crate::dbus::ApiError::SessionNotFound(s) => Self::SessionNotFound(s),
            crate::dbus::ApiError::SessionBusy(u) => Self::SessionBusy(u),
            crate::dbus::ApiError::State(s) => Self::State(s),
            other => Self::State(other.to_string()),
        }
    }
}

impl From<crate::dbus::ManagerDBusError> for Manager3DBusError {
    fn from(e: crate::dbus::ManagerDBusError) -> Self {
        match e {
            crate::dbus::ManagerDBusError::ZBus(e) => Self::ZBus(e),
            crate::dbus::ManagerDBusError::Denied(s) => Self::Denied(s),
            crate::dbus::ManagerDBusError::Challenge(s) => Self::Challenge(s),
            crate::dbus::ManagerDBusError::NotFound(s) => Self::NotFound(s),
            crate::dbus::ManagerDBusError::Exists(s) => Self::State(format!("exists: {s}")),
            crate::dbus::ManagerDBusError::SessionNotFound(s) => Self::SessionNotFound(s),
            crate::dbus::ManagerDBusError::SessionBusy(s) => Self::SessionBusy(s),
            crate::dbus::ManagerDBusError::State(s) => Self::State(s),
            crate::dbus::ManagerDBusError::IncompatibleVersion(s) => Self::IncompatibleVersion(s),
        }
    }
}

/// v3 signals emitted by the `org.namtor.Manager3` interface.
#[derive(Debug, Clone)]
pub enum Manager3Signal {
    EnrollmentProgress(EnrollmentProgressV3),
    EnrollmentCompleted {
        session_id: String,
        profile_id: String,
    },
    ProfileChanged {
        uid: u32,
        id: String,
    },
    StatusChanged(crate::dbus::StatusReport),
}

/// Internal per-session state for Manager3. Handles only: the capture itself
/// belongs to the session's worker thread.
#[derive(Clone)]
struct Manager3Session {
    uid: u32,
    receiver: EventReceiver,
    /// Unique bus name of the connection that started the session: its
    /// owner. Sessions are cancelled when it leaves the bus, the preview is
    /// for it alone, and only its asking counts as watching.
    bus_name: String,
    display_name: String,
    /// The capture's preview slot, held here so that reading it takes
    /// neither the worker registry's lock nor a word with the worker.
    preview: PreviewSlot,
    /// What the worker shows of itself, and where it is told that the owner
    /// is looking.
    status: WorkerStatus,
}

impl Manager3Session {
    /// Whether `peer` is the connection that started the session. A peer
    /// with no bus name owns nothing: two socket peers have the same (empty)
    /// name.
    fn is_owned_by(&self, peer: &PeerIdentity) -> bool {
        !peer.bus_name.is_empty() && peer.bus_name == self.bus_name
    }
}

/// Clears a flag when dropped, so that it is cleared on every way out of the
/// scope that set it.
struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Factory producing a fresh [`EmbedSource`] for each v3 enrollment session.
///
/// Fallible, unlike the v1 [`crate::dbus::EmbedFactory`]: the production
/// implementation loads ONNX weights off disk, which can fail, and a session
/// started with a broken embedder would capture nothing while reporting
/// success.
pub type Manager3EmbedFactory = Box<dyn FnMut() -> Result<Box<dyn EmbedSource>, ApiError> + Send>;

/// How long a method waits for a session's worker to answer. A worker
/// answers between two frames; one that has not by then is stuck in the
/// camera.
const WORKER_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How many unlock requests may be waiting for their password dialog at
/// once, over all callers (issue #56). Each is a thread in the daemon and a
/// question open at polkit, and any local session can ask.
pub(crate) const MAX_PENDING_UNLOCKS: usize = 4;

/// How many ids a save draws before it gives up on finding a free one. Ids
/// are random; a second draw is already a one-in-billions event.
const PROFILE_ID_DRAWS: usize = 4;

/// An unlock request that has been let through and has not been put to
/// polkit yet. Made by [`Manager3Service::begin_unlock`], used up by
/// [`Manager3Service::finish_unlock`].
#[derive(Debug, Clone)]
pub struct PendingUnlock {
    peer: PeerIdentity,
    /// Names the question at polkit, for cancelling it.
    request: String,
}

/// A fresh name for each question put to polkit.
fn next_unlock_request() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("namtor-unlock-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Whether `s` has the shape of an id this service hands out: `sess3-` and a
/// number. Anything else names no session, and is neither looked up nor
/// repeated to whoever sent it (issue #58).
fn is_session_id(s: &str) -> bool {
    s.strip_prefix("sess3-").is_some_and(|number| {
        (1..=20).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The answer for a session id that names no session.
fn no_such_session(session: &str) -> Manager3ApiError {
    Manager3ApiError::SessionNotFound(if is_session_id(session) {
        session.to_string()
    } else {
        "not a session id".into()
    })
}

/// v3 `org.namtor.Manager3` service. Continuous enrollment lifecycle
/// backed by the worker registry. No biometric material crosses the
/// `Manager3` interface. The service also answers `org.namtor.Preview1`, which
/// hands a session's owner a small picture of what the camera sees
/// ([`Self::preview_frame`]), and `org.namtor.Test1`, which tells an unlocked
/// caller how similar its own face was in a recognition test
/// ([`Self::recognize`]).
pub struct Manager3Service<P: PolkitAuthority> {
    polkit: P,
    store: Arc<dyn ProfileStore>,
    workers: Mutex<WorkerRegistry>,
    sessions: Mutex<HashMap<String, Manager3Session>>,
    signals: Mutex<Vec<Manager3Signal>>,
    /// Opened per session in [`Self::start_enrollment`]. Behind a `Mutex`
    /// because the factory is `FnMut` (it owns the camera inventory) while
    /// the service itself is shared across bus tasks.
    capture_factory: Option<Mutex<CaptureFactory>>,
    embed_factory: Option<Mutex<Manager3EmbedFactory>>,
    /// What runs a recognition test (issue #51): in the daemon, the PAM
    /// dispatcher. `None` where there is no verify engine to ask.
    recognition: Option<Arc<dyn RecognitionTester>>,
    /// Set while a recognition test has the camera. A second test and a new
    /// enrollment are told the camera is busy instead of opening it.
    recognizing: AtomicBool,
    /// The unlock requests polkit has not answered yet, by the caller's bus
    /// name, each with the name of its question (issue #56). Also the lock
    /// under which a caller is remembered and forgotten, so that a yes for a
    /// caller that has left is not remembered after the forgetting.
    pending_unlocks: Mutex<HashMap<String, String>>,
    /// How long a session captures with nobody watching it.
    unwatched_limit: Duration,
}

impl<P: PolkitAuthority> Manager3Service<P> {
    /// Construct without capture/embed factories. Sessions can be created and
    /// authorized but capture nothing — used by the bus-mechanics and
    /// authorization tests. Production must use [`Self::new_with_capture`].
    pub fn new(polkit: P, store: Arc<dyn ProfileStore>) -> Self {
        Self {
            polkit,
            store,
            workers: Mutex::new(WorkerRegistry::new()),
            sessions: Mutex::new(HashMap::new()),
            signals: Mutex::new(Vec::new()),
            capture_factory: None,
            embed_factory: None,
            recognition: None,
            recognizing: AtomicBool::new(false),
            pending_unlocks: Mutex::new(HashMap::new()),
            unwatched_limit: UNWATCHED_LIMIT,
        }
    }

    /// Give the service something to run recognition tests with
    /// ([`Self::recognize`]). Without it `org.namtor.Test1.Recognize` answers
    /// that the test is not available.
    pub fn with_recognition_tester(mut self, tester: Arc<dyn RecognitionTester>) -> Self {
        self.recognition = Some(tester);
        self
    }

    /// Change how long a session captures with nobody watching it, which is
    /// [`UNWATCHED_LIMIT`] otherwise. For tests, which cannot wait that long.
    pub fn with_unwatched_limit(mut self, limit: Duration) -> Self {
        self.unwatched_limit = limit;
        self
    }

    /// Construct with the factories real enrollment needs: one produces a
    /// [`CaptureSource`] from the selected camera, the other a production
    /// [`EmbedSource`]
    /// ([`PipelineEmbedSource`](crate::manager::embed::PipelineEmbedSource)).
    ///
    /// Both are opened lazily, per session, in [`Self::start_enrollment`] —
    /// the camera is not held open between enrollments.
    pub fn new_with_capture(
        polkit: P,
        store: Arc<dyn ProfileStore>,
        capture_factory: CaptureFactory,
        embed_factory: Manager3EmbedFactory,
    ) -> Self {
        let mut svc = Self::new(polkit, store);
        svc.capture_factory = Some(Mutex::new(capture_factory));
        svc.embed_factory = Some(Mutex::new(embed_factory));
        svc
    }

    /// Load an embedder and open a capture source for a new session, in that
    /// order. Returns `(None, None)` when no factories are configured.
    ///
    /// Opening the capture lights the emitter. The embedder is loaded first
    /// so that a model that loads slowly costs no emitter time, and one that
    /// does not load never touches the camera.
    ///
    /// A factory that fails is an error, not a silent downgrade: a session
    /// whose camera would not open must not be created and then report zero
    /// frames forever.
    #[allow(clippy::type_complexity)]
    fn build_capture_embed(
        &self,
    ) -> Result<(Option<Box<dyn CaptureSource>>, Option<Box<dyn EmbedSource>>), Manager3ApiError>
    {
        let embed = match self.embed_factory.as_ref() {
            Some(f) => Some(lock(f)().map_err(Manager3ApiError::from)?),
            None => None,
        };
        let capture = match self.capture_factory.as_ref() {
            Some(f) => Some(lock(f)().map_err(|e| match e {
                // A busy camera is the one capture failure the user can fix,
                // so it keeps its own error name all the way to the client
                // rather than being folded into a generic State error.
                crate::DaemonError::CameraBusy(detail) => Manager3ApiError::CameraBusy(detail),
                other => Manager3ApiError::State(format!("capture source: {other}")),
            })?),
            None => None,
        };
        Ok((capture, embed))
    }

    pub fn drain_signals(&self) -> Vec<Manager3Signal> {
        std::mem::take(&mut *lock(&self.signals))
    }

    fn authz(
        &self,
        action: &str,
        peer: &PeerIdentity,
        target_uid: u32,
    ) -> Result<(), Manager3ApiError> {
        match self.polkit.check(action, peer, target_uid) {
            AuthzDecision::Allowed => Ok(()),
            AuthzDecision::Challenge => Err(Manager3ApiError::Challenge(action.into())),
            AuthzDecision::Denied => Err(Manager3ApiError::Denied {
                action: action.into(),
            }),
        }
    }

    /// Session ids are counted from 1 by every daemon. They name a session
    /// to its clients for as long as it lasts and are not kept; what is kept,
    /// the profile, has an id of its own ([`crate::dbus::new_profile_id`]).
    fn gen_session_id() -> String {
        static C: AtomicU64 = AtomicU64::new(1);
        format!("sess3-{}", C.fetch_add(1, Ordering::Relaxed))
    }

    /// Cancel every enrollment session: the machine is about to suspend, or
    /// the service is stopping ([`Self::shutdown`]).
    ///
    /// Each session's worker owns a capture whose emitter guard darkens the
    /// IR emitter on drop, so shutting the workers down is what turns the
    /// emitter off. Same mechanism as a client disconnect, applied to all.
    /// Returns `(cancelled, stuck)`: how many sessions were ended, and how
    /// many workers did NOT join within the timeout.
    ///
    /// `stuck` is not cosmetic. A worker that does not join still owns its
    /// `EnrollmentCapture`, hence the capture source, hence the `EmitterGuard`
    /// whose `Drop` is the thing that actually darkens the IR emitter. If a
    /// worker is wedged in a blocking DQBUF against a camera that has stopped
    /// delivering — exactly what the start of a suspend causes — the session
    /// record is removed and the emitter stays lit. Reporting 0 cancelled and
    /// logging success there would put a false statement in the journal at the
    /// one moment it matters.
    pub fn cancel_all_sessions(&self) -> (usize, usize) {
        let open: Vec<String> = lock(&self.sessions).keys().cloned().collect();
        let stuck = open.iter().filter(|sid| !self.end_session(sid)).count();
        (open.len(), stuck)
    }

    /// Let go of everything a client left with the service: every session
    /// and every unlock request that is still waiting. For when the service
    /// stops, and for when it can no longer tell that a client has left.
    /// Returns what [`Self::cancel_all_sessions`] returns.
    pub fn shutdown(&self) -> (usize, usize) {
        let waiting: Vec<String> = lock(&self.pending_unlocks)
            .drain()
            .map(|(_, request)| request)
            .collect();
        for request in waiting {
            self.polkit.cancel_unlock(&request);
        }
        self.cancel_all_sessions()
    }

    /// `org.namtor.Access1.Unlock`: ask the caller's user to authenticate as
    /// an administrator. A yes holds until the caller leaves the bus; until
    /// then every method that changes something answers `Challenge`.
    ///
    /// Blocks while the password dialog is up. The bus does not call this:
    /// it calls [`Self::begin_unlock`] where it stands and
    /// [`Self::finish_unlock`] on a thread of its own (issue #56).
    pub fn unlock(&self, peer: &PeerIdentity) -> Result<(), Manager3ApiError> {
        match self.begin_unlock(peer)? {
            Some(pending) => self.finish_unlock(pending),
            None => Ok(()),
        }
    }

    /// The part of an unlock that is answered at once. `Ok(None)` for a
    /// caller that has nothing to ask for: root, and one that has unlocked
    /// already. `Ok(Some(_))` for one whose user has to be asked, which is
    /// [`Self::finish_unlock`]'s part and takes as long as the user does.
    ///
    /// A caller gets one dialog at a time, and all callers together a
    /// handful: a further request is refused here, with a `State` error and
    /// not as if a user had said no.
    pub fn begin_unlock(
        &self,
        peer: &PeerIdentity,
    ) -> Result<Option<PendingUnlock>, Manager3ApiError> {
        match self.polkit.check(action::MANAGE, peer, peer.uid) {
            AuthzDecision::Allowed => return Ok(None),
            // A peer the authority will not hear of at all: a socket peer.
            AuthzDecision::Denied => {
                return Err(Manager3ApiError::Denied {
                    action: action::MANAGE.into(),
                })
            }
            AuthzDecision::Challenge => {}
        }
        let mut waiting = lock(&self.pending_unlocks);
        if waiting.contains_key(&peer.bus_name) {
            return Err(Manager3ApiError::State(
                "an unlock request of this connection is already waiting for its answer".into(),
            ));
        }
        if waiting.len() >= MAX_PENDING_UNLOCKS {
            return Err(Manager3ApiError::State(
                "too many unlock requests are waiting for their answer".into(),
            ));
        }
        let request = next_unlock_request();
        waiting.insert(peer.bus_name.clone(), request.clone());
        Ok(Some(PendingUnlock {
            peer: peer.clone(),
            request,
        }))
    }

    /// Put a request [`Self::begin_unlock`] let through to the user, and
    /// wait for the answer. Blocks while the password dialog is up.
    ///
    /// A yes is remembered only for a caller that is still there: one that
    /// left the bus meanwhile has been forgotten already, and remembering it
    /// now would keep a name nothing will ever forget again.
    pub fn finish_unlock(&self, pending: PendingUnlock) -> Result<(), Manager3ApiError> {
        let PendingUnlock { peer, request } = pending;
        let answer = self.polkit.ask_unlock(&peer, &request);

        // Under the lock the caller is forgotten under when it leaves.
        let mut waiting = lock(&self.pending_unlocks);
        let still_there = waiting.get(&peer.bus_name) == Some(&request);
        if still_there {
            waiting.remove(&peer.bus_name);
        }
        match answer {
            UnlockAnswer::Granted if still_there => {
                self.polkit.remember(&peer.bus_name);
                tracing::info!(
                    uid = peer.uid,
                    bus_name = %peer.bus_name,
                    "manager unlocked for this connection"
                );
                Ok(())
            }
            // Nobody is left to read this.
            UnlockAnswer::Granted => Err(Manager3ApiError::UnlockUnavailable(
                NobodyToAsk::Withdrawn.detail().into(),
            )),
            UnlockAnswer::Refused => Err(Manager3ApiError::Denied {
                action: action::MANAGE.into(),
            }),
            UnlockAnswer::Unavailable(why) => {
                Err(Manager3ApiError::UnlockUnavailable(why.detail().into()))
            }
        }
    }

    /// Give up a request [`Self::begin_unlock`] let through that nobody is
    /// going to see answered. A no-op for one that has been answered.
    pub fn abandon_unlock(&self, pending: PendingUnlock) {
        let abandoned = {
            let mut waiting = lock(&self.pending_unlocks);
            let ours = waiting.get(&pending.peer.bus_name) == Some(&pending.request);
            if ours {
                waiting.remove(&pending.peer.bus_name);
            }
            ours
        };
        if abandoned {
            self.polkit.cancel_unlock(&pending.request);
        }
    }

    pub fn handle_disconnect_by_bus_name(&self, bus_name: &str) {
        // Forgotten under the lock a yes is remembered under: an answer that
        // arrives from now on finds its request gone.
        let withdrawn = {
            let mut waiting = lock(&self.pending_unlocks);
            self.polkit.forget(bus_name);
            waiting.remove(bus_name)
        };
        if let Some(request) = withdrawn {
            // Nobody is waiting for the answer; take the dialog down.
            self.polkit.cancel_unlock(&request);
        }
        let _ = self.disconnect_bus_name(bus_name);
    }

    /// End every session owned by `bus_name`. Returns how many workers failed
    /// to join within the timeout — each one is still holding a capture, and
    /// therefore an emitter that nothing has darkened.
    fn disconnect_bus_name(&self, bus_name: &str) -> usize {
        let owned: Vec<String> = {
            let sessions = lock(&self.sessions);
            sessions
                .iter()
                .filter(|(_, s)| s.bus_name == bus_name)
                .map(|(k, _)| k.clone())
                .collect()
        };
        owned.iter().filter(|sid| !self.end_session(sid)).count()
    }

    pub fn start_enrollment(
        &self,
        peer: &PeerIdentity,
        uid: u32,
        name: &str,
    ) -> Result<String, Manager3ApiError> {
        crate::dbus::validate_name(name)?;
        let action = if peer.uid == uid {
            action::ENROLL_SELF
        } else {
            action::ENROLL_OTHER
        };
        self.authz(action, peer, uid)?;
        // A recognition test has the camera for the next few seconds (issue
        // #51). Opening a capture under it would arm the emitter, fail on
        // the busy stream and switch the emitter off again on the way out,
        // under the test (#59).
        if self.recognizing.load(Ordering::SeqCst) {
            return Err(Manager3ApiError::CameraBusy(
                "a recognition test is using the camera".into(),
            ));
        }
        // And so would opening one under a scan the user is already running
        // (#59): asked before anything is opened. A session whose worker has
        // ended is not a scan in progress.
        self.forget_ended_sessions();
        if lock(&self.workers).contains(uid) {
            return Err(Manager3ApiError::SessionBusy(uid));
        }
        let (source, embed) = self.build_capture_embed()?;
        let capture = EnrollmentCapture::new(
            uid,
            peer.uid,
            peer.bus_name.clone(),
            name.to_string(),
            source,
            embed,
            100,
        );
        let session_id = Self::gen_session_id();
        let preview = capture.preview_slot();
        let (receiver, status) = {
            let mut workers = lock(&self.workers);
            workers
                .start_watched(uid, capture, SystemWorkerClock, self.unwatched_limit)
                .map_err(Manager3ApiError::from)?
        };
        lock(&self.sessions).insert(
            session_id.clone(),
            Manager3Session {
                uid,
                receiver,
                bus_name: peer.bus_name.clone(),
                display_name: name.to_string(),
                preview,
                status,
            },
        );
        Ok(session_id)
    }

    pub fn stop_enrollment(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<(), Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        self.ask(session, &s, WorkerCommand::Stop, review_ready)?;
        Ok(())
    }

    pub fn resume_enrollment(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<(), Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        self.ask(session, &s, WorkerCommand::Resume, |answer| {
            matches!(answer, WorkerEvent::Resumed).then_some(())
        })
    }

    pub fn review_enrollment(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<EnrollmentReviewV3, Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        let snap = self.ask(session, &s, WorkerCommand::Review, review_ready)?;
        Ok(EnrollmentReviewV3 {
            session: session.to_string(),
            ready_to_save: snap.ready_to_save,
            quality_percent: snap.quality_percent,
            diversity_percent: snap.diversity_percent,
            frames_accepted: snap.frames_accepted,
            guidance: snap.guidance,
        })
    }

    /// `PollProgress`: what the session has measured since it was last
    /// asked, and the phase it is in.
    ///
    /// The owner's asking is also what keeps a capture going (issue #57).
    /// One that was stopped because nobody asked says so here: the reply of
    /// a stopped session carries its last numbers and the phase `stopped`,
    /// every time, and `ResumeEnrollment` takes the capture up again.
    pub fn poll_progress(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<PollProgressReply, Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        if s.is_owned_by(peer) {
            s.status.note_watched();
        }
        let mut latest: Option<GuidanceProgress> = None;
        loop {
            match s.receiver.try_recv() {
                Some(WorkerEvent::Progress(p)) => {
                    self.push_progress(session, p.clone());
                    latest = Some(p);
                }
                // The capture failed and its worker with it. Nothing can be
                // done with what is left, so it goes, and the caller is told
                // why.
                Some(WorkerEvent::Error(reason)) => {
                    return Err(self.session_ended(session, Some(reason)));
                }
                Some(WorkerEvent::Cancelled) => {
                    self.end_session(session);
                    return Ok(PollProgressReply {
                        has_progress: false,
                        progress: empty_progress(session),
                    });
                }
                // The source ran out, which a camera does not do; the
                // progress drained before it is real and is reported (F15).
                // The rest are answers nobody is waiting for any more.
                Some(
                    WorkerEvent::Exhausted
                    | WorkerEvent::ReviewReady(_)
                    | WorkerEvent::Resumed
                    | WorkerEvent::Committed(_)
                    | WorkerEvent::Refused(_)
                    | WorkerEvent::CameraBusy(_),
                ) => {}
                None => break,
            }
        }
        if s.status.has_exited() {
            return Err(self.session_ended(session, None));
        }
        let stopped = s.status.phase() == CapturePhase::Stopped;
        let phase = if stopped { "stopped" } else { "capturing" };
        // A stopped session measures nothing new, and still has something
        // to say: that it is stopped.
        let shown = latest.or_else(|| stopped.then(|| s.status.latest_progress()).flatten());
        Ok(match shown {
            Some(p) => PollProgressReply {
                has_progress: true,
                progress: progress_v3(session, phase, p),
            },
            None => PollProgressReply {
                has_progress: stopped,
                progress: EnrollmentProgressV3 {
                    phase: phase.into(),
                    ..empty_progress(session)
                },
            },
        })
    }

    /// `CommitProfile`: store what a stopped session has gathered as a new
    /// profile, and end the session.
    ///
    /// The session ends only once the store has taken the profile. A save
    /// that fails for any reason leaves it as it was, stopped and
    /// reviewable, to be saved again, resumed or cancelled (issue #53).
    pub fn commit_profile(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<String, Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        for _ in 0..PROFILE_ID_DRAWS {
            // Asked for anew on every draw: the store takes them by value.
            let templates =
                self.ask(session, &s, WorkerCommand::Commit, |answer| match answer {
                    WorkerEvent::Committed(templates) => Some(templates),
                    _ => None,
                })?;
            // A scan that gathered too little has nothing to store. Saving
            // it anyway made a profile that is listed as enrolled and can
            // never match (issue #66). The session stays as it is: the scan
            // can be resumed or discarded.
            if templates.is_empty() {
                return Err(Manager3ApiError::State(
                    "the scan is not ready to save: it has too few usable views; \
                     resume it or discard it"
                        .into(),
                ));
            }
            let profile_id = crate::dbus::new_profile_id();
            let record = namtor_store::ProfileRecord {
                profile_id: namtor_store::ProfileId(profile_id.clone()),
                display_name: s.display_name.clone(),
                enabled: true,
                uid: s.uid,
                model_id: "sface_2021dec".into(),
                created_at_us: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_micros() as u64)
                    .unwrap_or(0),
                schema_version: 1,
                last_used_us: 0,
                extrinsics: None,
            };
            match self.store.create_profile(s.uid, record, templates) {
                Ok(()) => {
                    lock(&self.signals).push(Manager3Signal::EnrollmentCompleted {
                        session_id: session.to_string(),
                        profile_id: profile_id.clone(),
                    });
                    self.end_session(session);
                    return Ok(profile_id);
                }
                // The id is taken. Not the user's problem: draw another.
                Err(namtor_store::store::StoreError::ProfileExists(_)) => continue,
                Err(e) => return Err(Manager3ApiError::State(e.to_string())),
            }
        }
        Err(Manager3ApiError::State(
            "no free profile id was found; try again".into(),
        ))
    }

    /// `CancelEnrollment`: end the session and discard what it gathered.
    ///
    /// Always possible. The worker is told and waited for, and the session
    /// goes whether or not there was a worker left to tell (issue #62).
    pub fn cancel_enrollment(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<(), Manager3ApiError> {
        self.session_for(peer, session)?;
        self.end_session(session);
        Ok(())
    }

    /// `org.namtor.Preview1.GetFrame` (issue #47): the picture the person
    /// enrolling is shown so that they can centre their face. `Ok(None)`
    /// while the session has none, which is before its first frame and
    /// whenever it is not capturing.
    ///
    /// The caller has to pass what every other step of the session asks for,
    /// and then has to be the session's owner as well: the connection that
    /// started it, by its unique bus name. That name comes from the bus
    /// daemon and is never handed out twice, so neither another program of
    /// the same user nor root on a connection of its own is the owner. A
    /// peer with no bus name owns nothing.
    ///
    /// Asking for a frame is looking at the scan, which is what keeps it
    /// capturing (issue #57).
    pub fn preview_frame(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<Option<PreviewFrame>, Manager3ApiError> {
        let s = self.session_for(peer, session)?;
        if !s.is_owned_by(peer) {
            return Err(Manager3ApiError::Denied {
                action: "preview: not the connection that started this session".into(),
            });
        }
        s.status.note_watched();
        Ok(s.preview.get())
    }

    /// Whether `peer` may run a recognition test against `uid`: it has
    /// unlocked the manager, and `uid` is its own. root needs no unlock and
    /// may name anybody.
    ///
    /// Stricter than the rest of the manager, where an unlocked caller may
    /// act for any user. Enrolling somebody else's face is administration;
    /// reading how well somebody else's face matches is not.
    ///
    /// A lookup in the authority's memory, so the bus can ask before it
    /// commits a thread to the test.
    pub fn may_recognize(&self, peer: &PeerIdentity, uid: u32) -> Result<(), Manager3ApiError> {
        // A peer with no bus name came in over the PAM socket.
        if peer.bus_name.is_empty() {
            return Err(Manager3ApiError::Denied {
                action: "recognition test: not a bus client".into(),
            });
        }
        self.authz(action::MANAGE, peer, uid)?;
        if peer.uid != 0 && peer.uid != uid {
            return Err(Manager3ApiError::Denied {
                action: "recognition test: only for the caller's own profiles".into(),
            });
        }
        Ok(())
    }

    /// `org.namtor.Test1.Recognize` (issue #51): look at the face in front
    /// of the camera once, compare it with `uid`'s profiles, and say how
    /// similar it was.
    ///
    /// The one place a similarity leaves the daemon; see
    /// [`crate::recognition_test`] for what is told and
    /// [`Self::may_recognize`] for to whom. Blocks for as long as one
    /// verification takes.
    pub fn recognize(
        &self,
        peer: &PeerIdentity,
        uid: u32,
    ) -> Result<RecognitionOutcome, Manager3ApiError> {
        self.may_recognize(peer, uid)?;
        let tester = self.recognition.as_ref().ok_or_else(|| {
            Manager3ApiError::State("the recognition test is not available".into())
        })?;

        let result = self.run_recognition(tester.as_ref(), uid);

        // The audit line (spec §8.6): who was tested and what came of it.
        // The similarity is for the caller's screen and is not logged.
        tracing::info!(
            caller_uid = peer.uid,
            target_uid = uid,
            verdict = match &result {
                Ok(outcome) => outcome.verdict.as_wire(),
                Err(failure) => failure.as_audit(),
            },
            "recognition test"
        );

        result.map_err(|failure| match failure {
            RecognitionTestError::CameraBusy => {
                Manager3ApiError::CameraBusy(failure.detail().into())
            }
            other => Manager3ApiError::State(other.detail().into()),
        })
    }

    /// Run the test unless something in the manager has the camera, and
    /// keep everything else in the manager off it meanwhile.
    fn run_recognition(
        &self,
        tester: &dyn RecognitionTester,
        uid: u32,
    ) -> Result<RecognitionOutcome, RecognitionTestError> {
        // One test at a time.
        if self.recognizing.swap(true, Ordering::SeqCst) {
            return Err(RecognitionTestError::CameraBusy);
        }
        let _recognizing = ClearOnDrop(&self.recognizing);
        // An enrollment session owns the camera and its emitter for as long
        // as its worker lives, stopped or not. One whose worker has ended
        // has let go of both and is taken off the books here (issue #62).
        // The sessions lock is let go before the test starts: it runs for
        // seconds.
        self.forget_ended_sessions();
        let enrolling = !lock(&self.sessions).is_empty();
        if enrolling {
            return Err(RecognitionTestError::CameraBusy);
        }
        tester.test_recognition(uid)
    }

    /// Look up the target uid for a live enrollment session. Returns `None`
    /// when the session does not exist.
    pub fn session_uid(&self, session: &str) -> Option<u32> {
        lock(&self.sessions).get(session).map(|s| s.uid)
    }

    /// The session `peer` may act on.
    ///
    /// The caller is authorized before it is told whether the session
    /// exists (issue #58): one that has not unlocked gets `Challenge` for an
    /// id that names a session and for one that names none, and so learns
    /// nothing about either. The question is asked about the session's user
    /// where there is a session and about the caller's own otherwise; the
    /// daemon's authority answers the same whichever it is.
    fn session_for(
        &self,
        peer: &PeerIdentity,
        session: &str,
    ) -> Result<Manager3Session, Manager3ApiError> {
        let found = if is_session_id(session) {
            lock(&self.sessions).get(session).cloned()
        } else {
            None
        };
        let target = found.as_ref().map_or(peer.uid, |s| s.uid);
        let action = if peer.uid == target {
            action::ENROLL_SELF
        } else {
            action::ENROLL_OTHER
        };
        self.authz(action, peer, target)?;
        found.ok_or_else(|| no_such_session(session))
    }

    /// Give the session's worker `cmd` and wait for its answer, which is the
    /// event `answer` picks out.
    ///
    /// A worker that has ended takes the session with it
    /// ([`Self::session_ended`]); one that refuses the command or does not
    /// answer in time leaves the session as it is.
    fn ask<T>(
        &self,
        session: &str,
        s: &Manager3Session,
        cmd: WorkerCommand,
        mut answer: impl FnMut(WorkerEvent) -> Option<T>,
    ) -> Result<T, Manager3ApiError> {
        // Whatever is queued answers an earlier question or is progress
        // nobody polled for. Taken out, so that it is not taken for the
        // answer to this one.
        let mut progress = None;
        for earlier in s.receiver.drain() {
            match earlier {
                WorkerEvent::Error(reason) => return Err(self.session_ended(session, Some(reason))),
                WorkerEvent::Progress(p) => progress = Some(p),
                _ => {}
            }
        }
        // Sent in a statement of its own: the registry must be unlocked
        // again before a worker that is gone is taken out of it.
        let sent = lock(&self.workers).send_command(s.uid, cmd);
        match sent {
            Ok(()) => {}
            Err(SendError::Exited) => {
                let reason = last_words(&s.receiver);
                return Err(self.session_ended(session, reason));
            }
            Err(busy @ SendError::Backlog) => return Err(ApiError::from(busy).into()),
        }
        let deadline = Instant::now() + WORKER_ANSWER_TIMEOUT;
        let outcome = loop {
            match s.receiver.recv_timeout(Duration::from_millis(100)) {
                Some(WorkerEvent::Error(reason)) => {
                    break Err(self.session_ended(session, Some(reason)));
                }
                Some(WorkerEvent::Refused(reason)) => break Err(Manager3ApiError::State(reason)),
                // The one refusal with a name of its own: the caller can wait
                // for the camera and ask again.
                Some(WorkerEvent::CameraBusy(detail)) => {
                    break Err(Manager3ApiError::CameraBusy(detail));
                }
                Some(WorkerEvent::Progress(p)) => progress = Some(p),
                // An answer to a question that was given up on is not the
                // answer to this one.
                Some(other) => {
                    if let Some(found) = answer(other) {
                        break Ok(found);
                    }
                }
                None if s.status.has_exited() => {
                    let reason = last_words(&s.receiver);
                    break Err(self.session_ended(session, reason));
                }
                None => {}
            }
            if Instant::now() > deadline {
                break Err(Manager3ApiError::State(
                    "the enrollment session did not answer in time".into(),
                ));
            }
        };
        if let Some(p) = progress {
            self.push_progress(session, p);
        }
        outcome
    }

    fn push_progress(&self, session: &str, p: GuidanceProgress) {
        lock(&self.signals).push(Manager3Signal::EnrollmentProgress(progress_v3(
            session,
            "capturing",
            p,
        )));
    }

    /// The session's worker has ended on its own, and what it had gathered
    /// is gone with it: take the session off the books and say why. Nothing
    /// can be done with such a session, and one that stayed kept its user
    /// "busy" until the app that owned it was closed (issue #62).
    fn session_ended(&self, session: &str, reason: Option<String>) -> Manager3ApiError {
        self.end_session(session);
        Manager3ApiError::State(reason.unwrap_or_else(|| "the enrollment session has ended".into()))
    }

    /// Take the sessions whose worker has ended off the books. Nobody may
    /// have looked at them since, and they must not count as scans in
    /// progress.
    fn forget_ended_sessions(&self) {
        let ended: Vec<String> = lock(&self.sessions)
            .iter()
            .filter(|(_, s)| s.status.has_exited())
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in ended {
            self.end_session(&sid);
        }
    }

    /// Take `session` off the books and stop its worker, in whatever state
    /// either is. `false` when the worker did not stop within its join
    /// timeout: it is then still holding the capture, and with it an emitter
    /// that nothing has darkened.
    fn end_session(&self, session: &str) -> bool {
        let Some(ended) = lock(&self.sessions).remove(session) else {
            return true;
        };
        // The registry stays locked until the worker has let go of the
        // camera, so that an enrollment for the same user does not open it
        // under this one.
        let mut workers = lock(&self.workers);
        let Some(mut worker) = workers.remove(ended.uid) else {
            return true;
        };
        if worker.shutdown_and_join() {
            return true;
        }
        // `join` already took the JoinHandle, so `Drop` will not retry: this
        // worker is gone from our books and still running.
        tracing::warn!(
            uid = ended.uid,
            session,
            "enrollment worker did not stop within the join timeout; \
             it still holds the capture, so the IR emitter may stay armed"
        );
        false
    }
}

/// Why a worker that has ended did, if it left word: it queues its reason
/// before it goes. Empties the queue.
fn last_words(receiver: &EventReceiver) -> Option<String> {
    receiver.drain().into_iter().find_map(|event| match event {
        WorkerEvent::Error(reason) => Some(reason),
        _ => None,
    })
}

/// Picks a review out of a worker's answers.
fn review_ready(answer: WorkerEvent) -> Option<ReviewSnapshot> {
    match answer {
        WorkerEvent::ReviewReady(snapshot) => Some(snapshot),
        _ => None,
    }
}

fn progress_v3(session: &str, phase: &str, p: GuidanceProgress) -> EnrollmentProgressV3 {
    EnrollmentProgressV3 {
        session: session.to_string(),
        phase: phase.into(),
        quality_percent: p.quality_percent,
        diversity_percent: p.diversity_percent,
        frames_seen: p.frames_seen,
        frames_accepted: p.frames_accepted,
        frames_rejected: p.frames_rejected,
        quality_bucket: p.quality_bucket.0,
        guidance: crate::manager::session::guidance_to_snake_case(p.guidance),
    }
}

fn empty_progress(session: &str) -> EnrollmentProgressV3 {
    EnrollmentProgressV3 {
        session: session.to_string(),
        phase: "capturing".into(),
        quality_percent: 0,
        diversity_percent: 0,
        frames_seen: 0,
        frames_accepted: 0,
        frames_rejected: 0,
        quality_bucket: 0,
        guidance: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::contract;
    use crate::manager::polkit::StubPolkit;
    use crate::manager::store::NullProfileStore;
    use namtor_pam_config::Registry;
    use std::fs;
    use tempfile::TempDir;

    fn peer(uid: u32) -> PeerIdentity {
        PeerIdentity::for_testing(uid, format!(":1.{uid}"))
    }

    fn peer_no_bus(uid: u32) -> PeerIdentity {
        PeerIdentity::for_testing(uid, String::new())
    }

    /// Stage a stub `pam_namtor.so` so `enable` passes its module preflight,
    /// and return the root to hand to `with_module_root`. `pamd` is
    /// `<tmp>/pam.d`, so its parent is the staging root.
    fn stage_module_for(pamd: &std::path::Path) -> PathBuf {
        let root = pamd.parent().expect("pamd has a parent").to_path_buf();
        let dir = root.join("usr/lib/security");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pam_namtor.so"), b"").unwrap();
        root
    }

    fn write_service(dir: &std::path::Path, id: &str) {
        let content = "#%PAM-1.0\nauth required pam_unix.so\naccount required pam_unix.so\npassword required pam_unix.so\nsession required pam_unix.so\n";
        fs::write(dir.join(id), content).unwrap();
    }

    fn new_svc(pamd: &std::path::Path, registry: &std::path::Path) -> Manager2Service<StubPolkit> {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        Manager2Service::new(
            StubPolkit,
            store,
            pamd.to_path_buf(),
            registry.to_path_buf(),
        )
        .with_module_root(stage_module_for(pamd))
    }

    fn new_svc_fail_closed(
        pamd: &std::path::Path,
        registry: &std::path::Path,
    ) -> Manager2Service<crate::manager::polkit::SystemPolkit> {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        Manager2Service::new(
            crate::manager::polkit::SystemPolkit::for_testing(),
            store,
            pamd.to_path_buf(),
            registry.to_path_buf(),
        )
        .with_module_root(stage_module_for(pamd))
    }

    // ---- Guidance wire serialization ----

    /// Every [`Guidance`] variant the daemon can emit must survive the trip to
    /// the client parser. Regression guard for the `format!("{:?}").to_lowercase()`
    /// bug that emitted `movecloser`/`betterlighting`/... — unparseable by
    /// `namtor_client::types::Guidance::from_wire`, so the UI displayed the raw
    /// token to the user.
    #[test]
    fn every_guidance_variant_round_trips_over_the_wire() {
        use crate::manager::observation::{Guidance, QualityBucket};
        let all = [
            Guidance::Centering,
            Guidance::MoveCloser,
            Guidance::MoveBack,
            Guidance::BetterLighting,
            Guidance::HoldStill,
            Guidance::FaceFront,
            Guidance::LookingGood,
            Guidance::Capturing,
            Guidance::InsufficientPose,
        ];
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(StubPolkit, store);
        for g in all {
            svc.push_progress(
                "session-1",
                GuidanceProgress {
                    frames_seen: 10,
                    frames_accepted: 8,
                    frames_rejected: 2,
                    quality_percent: 50,
                    diversity_percent: 50,
                    quality_bucket: QualityBucket::MEDIUM,
                    guidance: g,
                },
            );
        }
        let signals = svc.drain_signals();
        assert_eq!(signals.len(), all.len(), "one signal per variant");
        for (sig, g) in signals.iter().zip(all) {
            let v3 = match sig {
                Manager3Signal::EnrollmentProgress(v3) => v3,
                other => panic!("expected EnrollmentProgress, got {other:?}"),
            };
            assert_eq!(
                v3.guidance,
                crate::manager::session::guidance_to_snake_case(g),
                "wire form must be the canonical snake_case mapping"
            );
            assert!(
                namtor_client::types::Guidance::from_wire(&v3.guidance).is_some(),
                "client cannot parse wire form {:?} for {g:?}",
                v3.guidance
            );
        }
    }

    // ---- ListPamServices ----

    #[test]
    fn list_pam_services_returns_classified_inventory() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");
        write_service(&pamd, "sudo");

        let svc = new_svc(&pamd, &registry);
        let services = svc.list_pam_services(&peer(1000)).unwrap();
        assert_eq!(services.len(), 2);
        let gdm = services.iter().find(|s| s.id == "gdm-password").unwrap();
        assert!(!gdm.enabled);
        assert_eq!(gdm.compatibility, PamServiceCompatibility::Safe);
    }

    #[test]
    fn list_pam_services_empty_dir_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();

        let svc = new_svc(&pamd, &registry);
        let services = svc.list_pam_services(&peer(1000)).unwrap();
        assert!(services.is_empty());
    }

    #[test]
    fn list_pam_services_no_polkit_required() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc_fail_closed(&pamd, &registry);
        let services = svc.list_pam_services(&peer(1000)).unwrap();
        assert!(!services.is_empty());
    }

    // ---- SetPamServiceEnabled: authorization ----

    #[test]
    fn set_pam_service_enabled_denied_for_non_admin() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(1000), "gdm-password", true)
            .unwrap_err();
        assert!(matches!(err, PamApiError::Denied { .. }));
    }

    /// An authority that records what it is asked and told. Asked to
    /// unlock, it says yes to uid 1000, that nobody could be asked for uid
    /// 3000, and no to everybody else.
    #[derive(Default, Clone)]
    struct RecordingPolkit {
        unlock_requests: Arc<Mutex<Vec<String>>>,
        /// The names of the questions, as `ask_unlock` was given them.
        questions: Arc<Mutex<Vec<String>>>,
        cancelled: Arc<Mutex<Vec<String>>>,
        remembered: Arc<Mutex<Vec<String>>>,
        forgotten: Arc<Mutex<Vec<String>>>,
    }

    impl PolkitAuthority for RecordingPolkit {
        fn check(&self, _a: &str, peer: &PeerIdentity, _t: u32) -> AuthzDecision {
            if self.remembered.lock().unwrap().contains(&peer.bus_name) {
                AuthzDecision::Allowed
            } else {
                AuthzDecision::Challenge
            }
        }
        fn ask_unlock(&self, peer: &PeerIdentity, request: &str) -> UnlockAnswer {
            self.unlock_requests
                .lock()
                .unwrap()
                .push(peer.bus_name.clone());
            self.questions.lock().unwrap().push(request.to_string());
            match peer.uid {
                1000 => UnlockAnswer::Granted,
                3000 => UnlockAnswer::Unavailable(NobodyToAsk::NoAgent),
                _ => UnlockAnswer::Refused,
            }
        }
        fn cancel_unlock(&self, request: &str) {
            self.cancelled.lock().unwrap().push(request.to_string());
        }
        fn remember(&self, bus_name: &str) {
            self.remembered.lock().unwrap().push(bus_name.to_string());
        }
        fn forget(&self, bus_name: &str) {
            self.remembered.lock().unwrap().retain(|n| n != bus_name);
            self.forgotten.lock().unwrap().push(bus_name.to_string());
        }
    }

    /// `org.namtor.Access1.Unlock` hands the caller to the authority, and a
    /// refusal reaches the client as `Denied`, not as a challenge to try the
    /// very thing that was just refused.
    #[test]
    fn unlock_asks_the_authority_about_the_caller() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);

        svc.unlock(&peer(1000)).expect("the authority said yes");
        let err = svc.unlock(&peer(2000)).unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "got {err:?}"
        );
        assert_eq!(
            *polkit.unlock_requests.lock().unwrap(),
            [peer(1000).bus_name, peer(2000).bus_name]
        );
    }

    /// A caller that leaves the bus takes its unlock with it.
    #[test]
    fn a_caller_that_disconnects_is_forgotten_by_the_authority() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);

        svc.handle_disconnect_by_bus_name(":1.42");
        assert_eq!(*polkit.forgotten.lock().unwrap(), [":1.42"]);
    }

    #[test]
    fn set_pam_service_enabled_challenged_when_polkit_says_challenge() {
        struct ChallengePolkit;
        impl PolkitAuthority for ChallengePolkit {
            fn check(&self, _a: &str, _p: &PeerIdentity, _t: u32) -> AuthzDecision {
                AuthzDecision::Challenge
            }
        }
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let module_root = stage_module_for(&pamd);
        let svc = Manager2Service::new(ChallengePolkit, store, pamd, registry)
            .with_module_root(module_root);
        let err = svc
            .set_pam_service_enabled(&peer(1000), "gdm-password", true)
            .unwrap_err();
        assert!(matches!(err, PamApiError::Challenge(_)));
    }

    #[test]
    fn set_pam_service_enabled_allowed_for_root() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let ok = svc
            .set_pam_service_enabled(&peer(0), "gdm-password", true)
            .unwrap();
        assert!(ok);
    }

    // ---- SetPamServiceEnabled: vanished sender fails closed ----

    #[test]
    fn set_pam_service_enabled_vanished_sender_denied() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc_fail_closed(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer_no_bus(0), "gdm-password", true)
            .unwrap_err();
        assert!(
            matches!(err, PamApiError::Denied { .. }),
            "vanished sender must deny even for root, got {err:?}"
        );
    }

    /// With no polkit to ask, nobody can unlock — and root needs no unlock
    /// (`sudo namtor-cli …`).
    #[test]
    fn set_pam_service_enabled_without_polkitd_is_for_root_only() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc_fail_closed(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(1000), "gdm-password", true)
            .unwrap_err();
        assert!(
            matches!(err, PamApiError::Challenge(_)),
            "a caller that has not unlocked must be challenged, got {err:?}"
        );

        let as_root = svc.set_pam_service_enabled(&peer(0), "gdm-password", true);
        assert!(
            !matches!(
                as_root,
                Err(PamApiError::Denied { .. } | PamApiError::Challenge(_))
            ),
            "root must get past authorization, got {as_root:?}"
        );
    }

    #[test]
    fn set_pam_service_enabled_forged_traversal_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(0), "../etc/passwd", true)
            .unwrap_err();
        assert!(
            matches!(err, PamApiError::Unsupported(ref s) if s.contains("invalid service id")),
            "traversal ID must be Unsupported, got {err:?}"
        );
    }

    #[test]
    fn set_pam_service_enabled_forged_dotfile_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(0), ".hidden", true)
            .unwrap_err();
        assert!(matches!(err, PamApiError::Unsupported(_)));
    }

    #[test]
    fn set_pam_service_enabled_forged_slash_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(0), "foo/bar", true)
            .unwrap_err();
        assert!(matches!(err, PamApiError::Unsupported(_)));
    }

    #[test]
    fn set_pam_service_enabled_empty_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc.set_pam_service_enabled(&peer(0), "", true).unwrap_err();
        assert!(matches!(err, PamApiError::Unsupported(_)));
    }

    #[test]
    fn set_pam_service_enabled_nonexistent_service_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let err = svc
            .set_pam_service_enabled(&peer(0), "nonexistent", true)
            .unwrap_err();
        assert!(matches!(err, PamApiError::NotFound(_)));
    }

    // ---- SetPamServiceEnabled: enable/disable round-trip ----

    #[test]
    fn enable_then_disable_round_trips() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let root = peer(0);

        let ok = svc
            .set_pam_service_enabled(&root, "gdm-password", true)
            .unwrap();
        assert!(ok);

        let services = svc.list_pam_services(&root).unwrap();
        let gdm = services.iter().find(|s| s.id == "gdm-password").unwrap();
        assert!(gdm.enabled);

        let ok = svc
            .set_pam_service_enabled(&root, "gdm-password", false)
            .unwrap();
        assert!(ok);

        let services = svc.list_pam_services(&root).unwrap();
        let gdm = services.iter().find(|s| s.id == "gdm-password").unwrap();
        assert!(!gdm.enabled);
    }

    #[test]
    fn kde_face_enable_disable_cycle() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "kde-face");

        let svc = new_svc(&pamd, &registry);
        let root = peer(0);

        let services = svc.list_pam_services(&root).unwrap();
        let kde = services.iter().find(|s| s.id == "kde-face").unwrap();
        assert!(!kde.enabled);
        assert_eq!(kde.compatibility, PamServiceCompatibility::Safe);

        assert!(svc
            .set_pam_service_enabled(&root, "kde-face", true)
            .unwrap());
        let services = svc.list_pam_services(&root).unwrap();
        let kde = services.iter().find(|s| s.id == "kde-face").unwrap();
        assert!(kde.enabled);

        assert!(svc
            .set_pam_service_enabled(&root, "kde-face", false)
            .unwrap());
        let services = svc.list_pam_services(&root).unwrap();
        let kde = services.iter().find(|s| s.id == "kde-face").unwrap();
        assert!(!kde.enabled);
    }

    // ---- PamServicesChanged signal ----

    #[test]
    fn set_pam_service_enabled_emits_pam_services_changed() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        svc.set_pam_service_enabled(&peer(0), "gdm-password", true)
            .unwrap();

        let signals = svc.drain_signals();
        assert_eq!(signals.len(), 1);
        match &signals[0] {
            PamSignal::PamServicesChanged(services) => {
                let gdm = services.iter().find(|s| s.id == "gdm-password").unwrap();
                assert!(gdm.enabled);
            }
            other => panic!("expected PamServicesChanged, got {other:?}"),
        }
    }

    #[test]
    fn list_pam_services_does_not_emit_signal() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc = new_svc(&pamd, &registry);
        let _ = svc.list_pam_services(&peer(1000)).unwrap();
        assert!(svc.drain_signals().is_empty());
    }

    // ---- Restart preserves registry ----

    #[test]
    fn restart_preserves_registry() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();
        write_service(&pamd, "gdm-password");

        let svc1 = new_svc(&pamd, &registry);
        svc1.set_pam_service_enabled(&peer(0), "gdm-password", true)
            .unwrap();

        let reg = Registry::load(&registry).unwrap();
        assert!(reg.is_enabled("gdm-password"));

        let svc2 = new_svc(&pamd, &registry);
        let services = svc2.list_pam_services(&peer(0)).unwrap();
        let gdm = services.iter().find(|s| s.id == "gdm-password").unwrap();
        assert!(gdm.enabled, "registry must persist across restart");
    }

    // ---- GetProtectionStatus ----

    #[test]
    fn get_protection_status_returns_store_status() {
        let tmp = TempDir::new().unwrap();
        let pamd = tmp.path().join("pam.d");
        let registry = tmp.path().join("registry");
        fs::create_dir_all(&pamd).unwrap();

        let svc = new_svc(&pamd, &registry);
        let status = svc.get_protection_status(&peer(1000)).unwrap();
        assert_eq!(status.sealing, contract::ProtectionKeyKind::Software);
        assert!(!status.warning.is_empty());
    }

    // ---- v1 interface unchanged ----

    #[test]
    fn v1_contract_constants_unchanged() {
        assert_eq!(contract::API_VERSION, 1);
        assert_eq!(contract::INTERFACE, "org.namtor.Manager");
        assert_eq!(contract::BUS_NAME, "org.namtor.Manager");
        assert_eq!(contract::OBJECT_PATH, "/org/namtor/Manager");
    }

    #[test]
    fn v2_contract_constants_unchanged() {
        assert_eq!(contract::API_VERSION_V2, 2);
        assert_eq!(contract::INTERFACE_V2, "org.namtor.Manager2");
    }

    #[test]
    fn error_mapping_covers_all_edit_errors() {
        assert!(matches!(
            map_edit_error(EditError::InvalidServiceId("x".into())),
            PamApiError::Unsupported(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::SymlinkRejected("x".into())),
            PamApiError::Unsupported(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::TargetMissing("x".into())),
            PamApiError::NotFound(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::NoAuthLines("x".into())),
            PamApiError::Unsupported(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::BackupChecksumMismatch("x".into())),
            PamApiError::Rollback(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::StaleEdit("x".into())),
            PamApiError::Conflict(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::CrashInjected("x".into())),
            PamApiError::Rollback(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::Io("x".into())),
            PamApiError::State(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::Registry("x".into())),
            PamApiError::State(_)
        ));
        assert!(matches!(
            map_edit_error(EditError::ModuleNotFound),
            PamApiError::Unsupported(_)
        ));
    }

    #[test]
    fn pcm_to_contract_info_maps_fields() {
        let pcm = PcmInfo {
            id: "gdm-password".into(),
            label: "GDM Password Login".into(),
            enabled: true,
            compatibility: PcmCompat::Safe,
            reason: "safe for insertion".into(),
        };
        let c = pcm_to_contract_info(pcm);
        assert_eq!(c.id, "gdm-password");
        assert_eq!(c.display_name, "GDM Password Login");
        assert!(c.enabled);
        assert_eq!(c.compatibility, PamServiceCompatibility::Safe);
        assert_eq!(c.description, "safe for insertion");
    }

    #[test]
    fn pcm_to_contract_compat_exhaustive() {
        assert_eq!(
            pcm_to_contract_compat(PcmCompat::Safe),
            PamServiceCompatibility::Safe
        );
        assert_eq!(
            pcm_to_contract_compat(PcmCompat::Unsupported),
            PamServiceCompatibility::Unsupported
        );
        assert_eq!(
            pcm_to_contract_compat(PcmCompat::Risky),
            PamServiceCompatibility::Risky
        );
    }

    #[test]
    fn pam_api_error_to_dbus_error_exhaustive() {
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Denied { action: "x".into() }),
            Manager2DBusError::Denied(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Challenge("x".into())),
            Manager2DBusError::Challenge(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::NotFound("x".into())),
            Manager2DBusError::NotFound(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Unsupported("x".into())),
            Manager2DBusError::Unsupported(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Rollback("x".into())),
            Manager2DBusError::Rollback(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Conflict("x".into())),
            Manager2DBusError::Conflict(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::State("x".into())),
            Manager2DBusError::State(_)
        ));
        assert!(matches!(
            Manager2DBusError::from(PamApiError::Io(std::io::Error::other("x"))),
            Manager2DBusError::State(_)
        ));
    }

    // -----------------------------------------------------------------------
    // v3 Manager3Service tests
    // -----------------------------------------------------------------------

    fn new_svc3() -> Manager3Service<StubPolkit> {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        Manager3Service::new(StubPolkit, store)
    }

    /// Paced greyscale replay source for the v3 wiring tests.
    ///
    /// Frames are served with a small delay so the session behaves like a
    /// live 30 fps camera rather than draining instantly: an instantly
    /// exhausted source makes `poll_progress` report `has_progress: false`
    /// regardless of how many frames were captured, which would test the
    /// wrong thing.
    struct ReplaySource3 {
        left: usize,
        fill: u8,
        started: bool,
    }

    impl ReplaySource3 {
        fn new(frames: usize, fill: u8) -> Self {
            Self {
                left: frames,
                fill,
                started: false,
            }
        }
    }

    impl namtor_capture::source::CaptureSource for ReplaySource3 {
        fn caps(&self) -> namtor_capture::source::SourceCaps {
            namtor_capture::source::SourceCaps {
                spectrum: namtor_capture::source::Spectrum::Ir,
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), namtor_capture::source::CaptureError> {
            self.started = true;
            Ok(())
        }
        fn next_frame(
            &mut self,
        ) -> Result<Option<namtor_capture::frame::Frame>, namtor_capture::source::CaptureError>
        {
            if !self.started {
                return Err(namtor_capture::source::CaptureError::NotStarted);
            }
            if self.left == 0 {
                return Ok(None);
            }
            self.left -= 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
            let fill = self.fill.wrapping_add(self.left as u8);
            Ok(Some(namtor_capture::frame::Frame {
                data: vec![fill; 64],
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                ts_mono: std::time::Duration::from_millis(0),
                sof: None,
                emitter: namtor_capture::frame::EmitterState::On,
                quality: None,
            }))
        }
        fn stop(&mut self) {
            self.started = false;
        }
    }

    fn new_svc3_with_sources() -> Manager3Service<StubPolkit> {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(|| Ok(Box::new(ReplaySource3::new(10_000, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        )
    }

    /// F15: a finite source that drains faster than the poll interval must
    /// still report the progress it produced.
    ///
    /// `poll_progress` accumulates `Progress` events into `latest`, but on
    /// draining `WorkerEvent::Exhausted` it used to `return` an empty reply
    /// immediately, throwing `latest` away. `ReviewReady`/`Committed` break
    /// out of the loop and keep it; `Exhausted` did not. A short enrollment
    /// therefore reported "no progress" no matter how many frames it had
    /// accepted, so the UI could show nothing at all for a fast capture.
    #[test]
    fn v3_poll_progress_keeps_progress_drained_alongside_exhausted() {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        // 3 frames, no pacing sleep: the worker finishes and pushes
        // Exhausted into the same queue pass as the Progress events.
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(|| Ok(Box::new(InstantSource3::new(3, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let sid = svc.start_enrollment(&peer(0), 0, "alice").expect("start");

        // Give the worker time to run the source to exhaustion so that a
        // single poll drains Progress AND Exhausted together.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let reply = svc.poll_progress(&peer(0), &sid).expect("poll");

        assert!(
            reply.has_progress,
            "progress drained alongside Exhausted was discarded: {reply:?}"
        );
        assert!(
            reply.progress.frames_seen > 0,
            "reported progress is empty: {:?}",
            reply.progress
        );
        svc.cancel_enrollment(&peer(0), &sid).ok();
    }

    /// Like [`ReplaySource3`] but with no per-frame delay, so it exhausts
    /// immediately. Exists to exercise the F15 path deliberately.
    struct InstantSource3 {
        left: usize,
        fill: u8,
        started: bool,
    }

    impl InstantSource3 {
        fn new(frames: usize, fill: u8) -> Self {
            Self {
                left: frames,
                fill,
                started: false,
            }
        }
    }

    impl namtor_capture::source::CaptureSource for InstantSource3 {
        fn caps(&self) -> namtor_capture::source::SourceCaps {
            namtor_capture::source::SourceCaps {
                spectrum: namtor_capture::source::Spectrum::Ir,
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), namtor_capture::source::CaptureError> {
            self.started = true;
            Ok(())
        }
        fn next_frame(
            &mut self,
        ) -> Result<Option<namtor_capture::frame::Frame>, namtor_capture::source::CaptureError>
        {
            if !self.started {
                return Err(namtor_capture::source::CaptureError::NotStarted);
            }
            if self.left == 0 {
                return Ok(None);
            }
            self.left -= 1;
            let fill = self.fill.wrapping_add(self.left as u8);
            Ok(Some(namtor_capture::frame::Frame {
                data: vec![fill; 64],
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                ts_mono: std::time::Duration::from_millis(0),
                sof: None,
                emitter: namtor_capture::frame::EmitterState::On,
                quality: None,
            }))
        }
        fn stop(&mut self) {
            self.started = false;
        }
    }

    /// Before task 3.6 `start_enrollment` passed `None, None` for both
    /// sources, so the worker's first `pump()` returned
    /// `ApiError::State("no capture source for session")` and tore the
    /// session down. GUI enrollment could not capture a single frame.
    #[test]
    fn v3_start_enrollment_wires_a_real_capture_and_embed_source() {
        let svc = new_svc3_with_sources();
        let sid = svc.start_enrollment(&peer(0), 0, "alice").expect("start");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut progressed = None;
        while std::time::Instant::now() < deadline {
            let reply = svc.poll_progress(&peer(0), &sid).expect("poll");
            if reply.has_progress && reply.progress.frames_accepted > 0 {
                progressed = Some(reply.progress);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let progress = progressed.expect("no progress from a wired session");
        assert!(progress.frames_seen > 0, "progress {progress:?}");
        assert!(progress.frames_accepted > 0, "progress {progress:?}");
        assert!(!progress.guidance.is_empty(), "progress {progress:?}");
        svc.cancel_enrollment(&peer(0), &sid).ok();
    }

    /// A camera that will not open must surface as an error from
    /// `StartEnrollment`, not as a session that silently produces nothing.
    #[test]
    fn v3_start_enrollment_reports_a_capture_open_failure() {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(|| Err(crate::DaemonError::Capture("no IR camera found".into()))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let err = svc.start_enrollment(&peer(0), 0, "alice").unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::State(ref m) if m.contains("no IR camera found")),
            "unexpected error {err:?}"
        );
        // The failed start must not have left a session behind.
        assert!(svc.start_enrollment(&peer(0), 0, "alice").is_err());
    }

    /// A camera held by another program must not arrive as a generic
    /// "Operation failed". It is the one capture failure the user can act
    /// on, so it keeps its own error name out to the client.
    #[test]
    fn v3_start_enrollment_reports_a_busy_camera_as_its_own_condition() {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(|| {
                Err(crate::DaemonError::CameraBusy(
                    "in use by another program (V4L2 VIDIOC_S_FMT returned EBUSY)".into(),
                ))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let err = svc.start_enrollment(&peer(0), 0, "alice").unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::CameraBusy(ref m) if m.contains("EBUSY")),
            "unexpected error {err:?}"
        );
        // And it must survive the hop onto the wire as a distinct name.
        let wire: Manager3DBusError = err.into();
        assert!(
            matches!(wire, Manager3DBusError::CameraBusy(_)),
            "unexpected wire error {wire:?}"
        );
        // The literal name the clients switch on. Renaming the variant
        // renames the wire error, which would silently drop every client
        // back to a generic failure.
        assert_eq!(
            zbus::DBusError::name(&wire).as_str(),
            "org.namtor.Error.CameraBusy"
        );
        // A failed start still leaves no session behind.
        assert!(svc.start_enrollment(&peer(0), 0, "alice").is_err());
    }

    /// Without factories the service still creates sessions, which is what
    /// the authorization and bus-mechanics tests rely on.
    #[test]
    fn v3_start_enrollment_without_factories_still_creates_a_session() {
        let svc = new_svc3();
        assert!(svc.start_enrollment(&peer(0), 0, "alice").is_ok());
    }

    #[test]
    fn v3_start_enrollment_returns_session_id() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(0), 0, "test").unwrap();
        assert!(sid.starts_with("sess3-"));
    }

    /// One scan per user at a time. With a camera behind it: a session
    /// whose worker has ended is not a scan in progress (issue #62).
    #[test]
    fn v3_duplicate_session_rejected() {
        let svc = new_svc3_with_sources();
        let sid1 = svc.start_enrollment(&peer(0), 0, "test").unwrap();
        let err = svc.start_enrollment(&peer(0), 0, "test2").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionBusy(0)));
        svc.cancel_enrollment(&peer(0), &sid1).ok();
    }

    #[test]
    fn v3_unauthorized_uid_denied() {
        let svc = new_svc3();
        // StubPolkit denies cross-user enrollment
        let err = svc.start_enrollment(&peer(1000), 1001, "test").unwrap_err();
        assert!(matches!(err, Manager3ApiError::Denied { .. }));
    }

    #[test]
    fn v3_review_unknown_session() {
        let svc = new_svc3();
        let err = svc.review_enrollment(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_cancel_unknown_session() {
        let svc = new_svc3();
        let err = svc.cancel_enrollment(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_commit_unknown_session() {
        let svc = new_svc3();
        let err = svc.commit_profile(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_stop_unknown_session() {
        let svc = new_svc3();
        let err = svc.stop_enrollment(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_resume_unknown_session() {
        let svc = new_svc3();
        let err = svc.resume_enrollment(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_negotiate_version_mismatch() {
        use crate::manager::contract::negotiate_version_v3;
        let err = negotiate_version_v3(2).unwrap_err();
        assert_eq!(err.requested, 2);
        assert_eq!(err.supported, 3);
    }

    #[test]
    fn v3_api_version_is_frozen() {
        use crate::manager::contract::API_VERSION_V3;
        assert_eq!(API_VERSION_V3, 3);
    }

    #[test]
    fn v3_handle_disconnect_by_bus_name() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(0), 0, "test").unwrap();
        assert!(lock(&svc.sessions).contains_key(&sid));
        let bus_name = peer(0).bus_name;
        svc.handle_disconnect_by_bus_name(&bus_name);
        assert!(!lock(&svc.sessions).contains_key(&sid));
    }

    /// Suspend cancels every enrollment session, from every client.
    ///
    /// Each session's worker owns a capture whose emitter guard darkens the IR
    /// emitter on drop; with no `PrepareForSleep` handling, a session open when
    /// the lid closed kept the emitter armed through suspend.
    #[test]
    fn v3_cancel_all_sessions_ends_every_session() {
        // With cameras behind them: a session whose worker has ended is
        // taken off the books by the next start (issue #62).
        let svc = new_svc3_with_sources();
        let a = svc.start_enrollment(&peer(0), 0, "root-profile").unwrap();
        let b = svc.start_enrollment(&peer(1000), 1000, "alice").unwrap();
        assert!(lock(&svc.sessions).contains_key(&a));
        assert!(lock(&svc.sessions).contains_key(&b));

        let (cancelled, stuck) = svc.cancel_all_sessions();

        assert_eq!(cancelled, 2, "both sessions were open");
        assert_eq!(stuck, 0, "no worker should outlive its join timeout here");
        assert!(
            lock(&svc.sessions).is_empty(),
            "no session may survive suspend"
        );
    }

    #[test]
    fn v3_cancel_all_sessions_with_none_open_is_a_noop() {
        let svc = new_svc3();
        assert_eq!(svc.cancel_all_sessions(), (0, 0));
        assert!(lock(&svc.sessions).is_empty());
    }

    #[test]
    fn v3_drain_signals() {
        let svc = new_svc3();
        let _ = svc.start_enrollment(&peer(0), 0, "test");
        let signals = svc.drain_signals();
        // With no capture source, no progress signals are generated
        assert!(signals.is_empty());
    }

    // ---- session_uid lookup (SEC-5 task 5) ----

    #[test]
    fn v3_session_uid_returns_uid_for_known_session() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(0), 1000, "alice").unwrap();
        assert_eq!(svc.session_uid(&sid), Some(1000));
    }

    #[test]
    fn v3_session_uid_returns_none_for_unknown_session() {
        let svc = new_svc3();
        assert_eq!(svc.session_uid("nonexistent"), None);
    }

    // ---- PollProgress peer authz (SEC-5 tasks 6-7) ----

    #[test]
    fn v3_poll_progress_own_user_passes_authz() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(1000), 1000, "alice").unwrap();
        let result = svc.poll_progress(&peer(1000), &sid);
        assert!(
            !matches!(result, Err(Manager3ApiError::Denied { .. })),
            "own-user poll must pass authz (not Denied), got {result:?}"
        );
    }

    #[test]
    fn v3_poll_progress_cross_user_denied() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(0), 1000, "alice").unwrap();
        let err = svc.poll_progress(&peer(2000), &sid).unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "cross-user poll must be denied, got {err:?}"
        );
    }

    #[test]
    fn v3_poll_progress_unknown_session_not_found() {
        let svc = new_svc3();
        let err = svc.poll_progress(&peer(0), "nonexistent").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    #[test]
    fn v3_poll_progress_root_admin_allowed_for_other_uid() {
        let svc = new_svc3();
        let sid = svc.start_enrollment(&peer(0), 1000, "alice").unwrap();
        // Root admin auth passes (not Denied); poll returns State error
        // because new_svc3() has no capture source — the test verifies
        // auth, not capture.
        let result = svc.poll_progress(&peer(0), &sid);
        assert!(
            !matches!(result, Err(Manager3ApiError::Denied { .. })),
            "root admin should not be denied"
        );
    }

    // ---- Preview1.GetFrame (issue #47) ----

    /// Ask for the preview until there is one, as the settings app does.
    fn wait_for_preview<P: PolkitAuthority>(
        svc: &Manager3Service<P>,
        owner: &PeerIdentity,
        session: &str,
    ) -> PreviewFrame {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Some(frame) = svc
                .preview_frame(owner, session)
                .expect("the owner may ask")
            {
                return frame;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("a capturing session never offered a preview");
    }

    #[test]
    fn v3_preview_reaches_the_connection_that_started_the_session() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");

        let frame = wait_for_preview(&svc, &owner, &sid);

        assert_eq!((frame.width, frame.height), (8, 8));
        assert_eq!(frame.pixels.len(), 64);
        svc.cancel_enrollment(&owner, &sid).ok();
    }

    /// The picture belongs to one connection. Another program of the same
    /// user is somebody else: it may enrol for that user, and still does not
    /// get to watch this session.
    #[test]
    fn v3_preview_is_refused_to_another_connection_of_the_same_user() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        let same_user = PeerIdentity::for_testing(1000, ":1.4711".into());
        let err = svc.preview_frame(&same_user, &sid).unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "got {err:?}"
        );
        svc.cancel_enrollment(&owner, &sid).ok();
    }

    /// root may do anything to the session, and still is not the person
    /// sitting in front of the camera.
    #[test]
    fn v3_preview_is_refused_to_root_on_another_connection() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        let err = svc.preview_frame(&peer(0), &sid).unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "got {err:?}"
        );
        svc.cancel_enrollment(&owner, &sid).ok();
    }

    /// A peer with no bus name is a socket peer. Two of them have the same
    /// (empty) name, which must not count as being the same connection.
    #[test]
    fn v3_preview_is_refused_to_a_peer_without_a_bus_name() {
        let svc = new_svc3_with_sources();
        // StubPolkit lets any peer enrol for its own uid.
        let nameless = peer_no_bus(1000);
        let sid = svc
            .start_enrollment(&nameless, 1000, "alice")
            .expect("start");

        let err = svc.preview_frame(&nameless, &sid).unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn v3_preview_unknown_session() {
        let svc = new_svc3();
        let err = svc.preview_frame(&peer(0), "unknown").unwrap_err();
        assert!(matches!(err, Manager3ApiError::SessionNotFound(_)));
    }

    /// An authority that can be locked again after it let a session start.
    #[derive(Clone, Default)]
    struct LockablePolkit {
        locked: Arc<std::sync::atomic::AtomicBool>,
    }

    impl PolkitAuthority for LockablePolkit {
        fn check(&self, _a: &str, _p: &PeerIdentity, _t: u32) -> AuthzDecision {
            if self.locked.load(std::sync::atomic::Ordering::SeqCst) {
                AuthzDecision::Challenge
            } else {
                AuthzDecision::Allowed
            }
        }
    }

    /// Being the owner is not enough on its own: the preview sits behind the
    /// same unlock as every other step of the session.
    #[test]
    fn v3_preview_is_refused_to_a_caller_that_is_not_unlocked() {
        let polkit = LockablePolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            polkit.clone(),
            store,
            Box::new(|| Ok(Box::new(ReplaySource3::new(10_000, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        polkit
            .locked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = svc.preview_frame(&owner, &sid).unwrap_err();

        assert!(matches!(err, Manager3ApiError::Challenge(_)), "got {err:?}");
        polkit
            .locked
            .store(false, std::sync::atomic::Ordering::SeqCst);
        svc.cancel_enrollment(&owner, &sid).ok();
    }

    /// No frame is not an error: the session exists and has nothing to show
    /// yet. Here it never will, because it has no camera.
    #[test]
    fn v3_preview_is_empty_while_there_is_no_frame() {
        let svc = new_svc3();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        assert_eq!(svc.preview_frame(&owner, &sid).expect("owner"), None);
    }

    #[test]
    fn v3_preview_is_gone_once_the_session_stops_and_the_session_with_it_on_cancel() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        svc.stop_enrollment(&owner, &sid).expect("stop");
        assert_eq!(svc.preview_frame(&owner, &sid).expect("owner"), None);

        svc.cancel_enrollment(&owner, &sid).expect("cancel");
        let err = svc.preview_frame(&owner, &sid).unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::SessionNotFound(_)),
            "got {err:?}"
        );
    }

    // ---- Test1.Recognize (issue #51) ----

    use crate::manager::polkit::SystemPolkit;
    use crate::recognition_test::{
        RecognitionOutcome, RecognitionTestError, RecognitionTester, TestLiveness, TestVerdict,
    };

    /// A tester that answers what it was built with and notes who it was
    /// asked about.
    struct CannedTester {
        answer: Result<RecognitionOutcome, RecognitionTestError>,
        asked: Arc<Mutex<Vec<u32>>>,
    }

    impl RecognitionTester for CannedTester {
        fn test_recognition(
            &self,
            target_uid: u32,
        ) -> Result<RecognitionOutcome, RecognitionTestError> {
            self.asked.lock().unwrap().push(target_uid);
            self.answer
        }
    }

    fn recognised() -> RecognitionOutcome {
        RecognitionOutcome {
            verdict: TestVerdict::Match,
            similarity_percent: 71,
            accept_from_percent: 36,
            liveness: TestLiveness::Passed,
        }
    }

    /// A service behind the real authority, with a canned tester. Returns the
    /// authority (to unlock callers) and the uids the tester was asked about.
    fn recognition_svc(
        answer: Result<RecognitionOutcome, RecognitionTestError>,
    ) -> (
        Manager3Service<SystemPolkit>,
        SystemPolkit,
        Arc<Mutex<Vec<u32>>>,
    ) {
        let polkit = SystemPolkit::for_testing();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store).with_recognition_tester(Arc::new(
            CannedTester {
                answer,
                asked: Arc::clone(&asked),
            },
        ));
        (svc, polkit, asked)
    }

    fn unlocked(polkit: &SystemPolkit, uid: u32) -> PeerIdentity {
        let caller = peer(uid);
        polkit.unlock_for_testing(&caller.bus_name);
        caller
    }

    #[test]
    fn recognize_answers_an_unlocked_caller_about_itself() {
        let (svc, polkit, asked) = recognition_svc(Ok(recognised()));
        let alice = unlocked(&polkit, 1000);

        let outcome = svc.recognize(&alice, 1000).expect("an unlocked caller");

        assert_eq!(outcome, recognised());
        assert_eq!(*asked.lock().unwrap(), [1000]);
    }

    /// Until a caller has unlocked there is no test, and the answer says
    /// what is missing.
    #[test]
    fn recognize_challenges_a_caller_that_has_not_unlocked() {
        let (svc, _polkit, asked) = recognition_svc(Ok(recognised()));

        let err = svc.recognize(&peer(1000), 1000).unwrap_err();

        assert!(matches!(err, Manager3ApiError::Challenge(_)), "got {err:?}");
        assert!(asked.lock().unwrap().is_empty(), "the camera was not used");
    }

    /// A peer with no bus name came in over the PAM socket. Nothing on this
    /// path is for it, whatever its uid.
    #[test]
    fn recognize_refuses_a_socket_peer() {
        let (svc, polkit, asked) = recognition_svc(Ok(recognised()));
        // Even if the empty name were somehow in the unlocked set.
        polkit.unlock_for_testing("");

        for uid in [1000, 0] {
            let err = svc.recognize(&peer_no_bus(uid), uid).unwrap_err();
            assert!(
                matches!(err, Manager3ApiError::Denied { .. }),
                "uid {uid}: got {err:?}"
            );
        }
        assert!(asked.lock().unwrap().is_empty());
    }

    /// Unlocking lets a caller manage other users' profiles. It does not let
    /// it find out how well somebody else's face matches.
    #[test]
    fn recognize_refuses_an_unlocked_caller_asking_about_somebody_else() {
        let (svc, polkit, asked) = recognition_svc(Ok(recognised()));
        let alice = unlocked(&polkit, 1000);

        let err = svc.recognize(&alice, 2000).unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::Denied { .. }),
            "got {err:?}"
        );
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn recognize_lets_root_name_any_uid() {
        let (svc, _polkit, asked) = recognition_svc(Ok(recognised()));

        svc.recognize(&peer(0), 1000).expect("root needs no unlock");
        svc.recognize(&peer(0), 0).expect("its own uid included");

        assert_eq!(*asked.lock().unwrap(), [1000, 0]);
    }

    /// An enrollment session owns the camera and its emitter. A test started
    /// meanwhile is told so, without the camera being opened under the
    /// session.
    #[test]
    fn recognize_is_busy_while_an_enrollment_session_is_open() {
        // A session with a camera behind it. One without loses its worker
        // on the first pump, and a session whose worker has ended holds no
        // camera and does not count (issue #62).
        let polkit = SystemPolkit::for_testing();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            polkit.clone(),
            store,
            Box::new(|| Ok(Box::new(ReplaySource3::new(10_000, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        )
        .with_recognition_tester(Arc::new(CannedTester {
            answer: Ok(recognised()),
            asked: Arc::clone(&asked),
        }));
        let alice = unlocked(&polkit, 1000);
        let session = svc.start_enrollment(&alice, 1000, "alice").expect("start");

        let err = svc.recognize(&alice, 1000).unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::CameraBusy(_)),
            "got {err:?}"
        );
        assert!(asked.lock().unwrap().is_empty(), "the camera was not used");

        svc.cancel_enrollment(&alice, &session).expect("cancel");
        svc.recognize(&alice, 1000)
            .expect("free again once the session is gone");
    }

    /// The tester's own "busy" (an authentication in flight, another program)
    /// keeps the wire name the clients switch on.
    #[test]
    fn recognize_keeps_a_busy_camera_as_its_own_condition() {
        let (svc, polkit, _asked) = recognition_svc(Err(RecognitionTestError::CameraBusy));
        let alice = unlocked(&polkit, 1000);

        let err = svc.recognize(&alice, 1000).unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::CameraBusy(_)),
            "got {err:?}"
        );
        let wire: Manager3DBusError = err.into();
        assert_eq!(
            zbus::DBusError::name(&wire).as_str(),
            "org.namtor.Error.CameraBusy"
        );
    }

    /// Every other failure is a State error carrying fixed text.
    #[test]
    fn recognize_reports_other_failures_in_fixed_words() {
        for failure in [
            RecognitionTestError::NoCamera,
            RecognitionTestError::NoFrames,
            RecognitionTestError::Failed,
        ] {
            let (svc, polkit, _asked) = recognition_svc(Err(failure));
            let alice = unlocked(&polkit, 1000);

            let err = svc.recognize(&alice, 1000).unwrap_err();

            assert!(
                matches!(err, Manager3ApiError::State(ref said) if said == failure.detail()),
                "{failure:?}: got {err:?}"
            );
        }
    }

    /// A service built without a tester (no verify engine behind it) says
    /// the test is not available instead of pretending to have run one.
    #[test]
    fn recognize_without_a_tester_is_not_available() {
        let polkit = SystemPolkit::for_testing();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);
        let alice = unlocked(&polkit, 1000);

        let err = svc.recognize(&alice, 1000).unwrap_err();

        assert!(matches!(err, Manager3ApiError::State(_)), "got {err:?}");
    }

    /// A tester that stays inside its test until it is told to finish.
    struct HeldTester {
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl RecognitionTester for HeldTester {
        fn test_recognition(
            &self,
            _target_uid: u32,
        ) -> Result<RecognitionOutcome, RecognitionTestError> {
            self.entered
                .lock()
                .unwrap()
                .send(())
                .expect("somebody waits");
            self.release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("released");
            Ok(recognised())
        }
    }

    /// The other direction: while a test has the camera, nothing else in the
    /// manager opens it. An enrollment started under a test would arm the
    /// emitter for itself, fail on the busy stream, and switch the emitter
    /// off on its way out, under the test (issue #59).
    #[test]
    fn nothing_else_takes_the_camera_while_a_recognition_test_runs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let polkit = SystemPolkit::for_testing();
        let opened = Arc::new(AtomicUsize::new(0));
        let opens = Arc::clone(&opened);
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Arc::new(
            Manager3Service::new_with_capture(
                polkit.clone(),
                store,
                Box::new(move || {
                    opens.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(ReplaySource3::new(10_000, 120)))
                }),
                Box::new(|| {
                    Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                        as Box<dyn crate::manager::session::EmbedSource>)
                }),
            )
            .with_recognition_tester(Arc::new(HeldTester {
                entered: Mutex::new(entered_tx),
                release: Mutex::new(release_rx),
            })),
        );
        let alice = unlocked(&polkit, 1000);

        let testing = {
            let svc = Arc::clone(&svc);
            let alice = alice.clone();
            std::thread::spawn(move || svc.recognize(&alice, 1000))
        };
        entered
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the test started");

        let enrollment = svc.start_enrollment(&alice, 1000, "alice");
        let second_test = svc.recognize(&alice, 1000);

        release.send(()).expect("the test is waiting");
        let first_test = testing.join().expect("the testing thread");

        assert!(
            matches!(enrollment, Err(Manager3ApiError::CameraBusy(_))),
            "an enrollment under a running test must be busy, got {enrollment:?}"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "and must not have opened the camera to find that out"
        );
        assert!(
            matches!(second_test, Err(Manager3ApiError::CameraBusy(_))),
            "one test at a time, got {second_test:?}"
        );
        assert!(first_test.is_ok(), "the first test is undisturbed");

        // Over: the camera can be had again.
        let session = svc
            .start_enrollment(&alice, 1000, "alice")
            .expect("free once the test is over");
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        svc.cancel_enrollment(&alice, &session).ok();
    }

    /// `(level, message, fields)` of every event logged while `run` runs.
    fn logged(run: impl FnOnce()) -> Vec<(tracing::Level, String, String)> {
        use tracing::field::Visit;
        use tracing_subscriber::layer::SubscriberExt;

        type Events = Arc<Mutex<Vec<(tracing::Level, String, String)>>>;
        struct Capture(Events);
        #[derive(Default)]
        struct Fields {
            message: String,
            values: String,
        }
        impl Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                } else {
                    self.values
                        .push_str(&format!("{}={:?} ", field.name(), value));
                }
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.message = value.to_string();
                } else {
                    self.values
                        .push_str(&format!("{}={} ", field.name(), value));
                }
            }
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                self.0.lock().unwrap().push((
                    *event.metadata().level(),
                    fields.message,
                    fields.values,
                ));
            }
        }

        let events: Events = Arc::default();
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&events)));
        let guard = tracing::subscriber::set_default(subscriber);
        // While a process has exactly one subscriber, tracing decides
        // whether a line it has not seen before is wanted by asking the
        // thread that reaches it first. Another test's thread, which has no
        // subscriber, could so decide for everybody that nobody wants the
        // audit line, and this one then recorded nothing (seen: 2 runs in
        // 60). A second subscriber makes tracing ask them all.
        let second = tracing::Dispatch::new(tracing_subscriber::registry());
        run();
        drop(second);
        drop(guard);
        let seen = events.lock().unwrap().clone();
        seen
    }

    /// Spec §8.6: who was tested and what came of it, and no number.
    #[test]
    fn recognize_writes_one_audit_line_with_uid_and_verdict_and_no_number() {
        let (svc, polkit, _asked) = recognition_svc(Ok(recognised()));
        let alice = unlocked(&polkit, 1000);

        let events = logged(|| {
            svc.recognize(&alice, 1000).expect("a verdict");
        });

        let audit: Vec<_> = events
            .iter()
            .filter(|(level, _, _)| *level == tracing::Level::INFO)
            .collect();
        assert_eq!(audit.len(), 1, "exactly one audit line: {events:?}");
        let (_, message, fields) = audit[0];
        assert!(message.contains("recognition test"), "{message}");
        assert!(fields.contains("target_uid=1000"), "{fields}");
        assert!(fields.contains("verdict=match"), "{fields}");
        for number in ["71", "36"] {
            assert!(
                !fields.contains(number),
                "the audit line leaks {number}: {fields}"
            );
        }
        for word in ["similar", "score", "threshold", "liveness", "accept"] {
            assert!(
                !fields.contains(word),
                "the audit line says {word}: {fields}"
            );
        }
    }

    /// A test that could not run is a line too; a call that was refused is
    /// not a test.
    #[test]
    fn recognize_audits_a_test_that_failed_and_not_a_call_that_was_refused() {
        let (svc, polkit, _asked) = recognition_svc(Err(RecognitionTestError::CameraBusy));
        let alice = unlocked(&polkit, 1000);

        let events = logged(|| {
            let _ = svc.recognize(&alice, 1000);
        });
        let audit: Vec<_> = events
            .iter()
            .filter(|(level, _, _)| *level == tracing::Level::INFO)
            .collect();
        assert_eq!(audit.len(), 1, "{events:?}");
        assert!(audit[0].2.contains("verdict=camera_busy"), "{:?}", audit[0]);

        let events = logged(|| {
            let _ = svc.recognize(&peer(2000), 2000);
            let _ = svc.recognize(&alice, 2000);
        });
        assert!(
            events
                .iter()
                .all(|(level, _, _)| *level != tracing::Level::INFO),
            "{events:?}"
        );
    }

    // ---- Saving a scan (issue #53) ----

    /// An encrypted store on disk, as the daemon has one.
    fn store_on_disk() -> (TempDir, Arc<dyn ProfileStore>) {
        let dir = TempDir::new().unwrap();
        let key_path = dir.path().join("key");
        let mut selector = namtor_store::crypto::BackendSelector::file()
            .with_root_secret_path(dir.path().join("root_secret"));
        let store =
            namtor_store::TemplateStore::open_with_selector(dir.path(), &key_path, &mut selector)
                .unwrap();
        let store: Arc<dyn ProfileStore> = Arc::new(
            crate::manager::store::TemplateProfileStore::new(Arc::new(store)),
        );
        (dir, store)
    }

    use crate::dbus::test_support::RefusingStore;

    /// A service with a camera and an embedder, over `store`.
    fn svc3_over(store: Arc<dyn ProfileStore>) -> Manager3Service<StubPolkit> {
        Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(|| Ok(Box::new(ReplaySource3::new(10_000, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        )
    }

    /// A scan of `owner`'s own face that has gathered enough to be saved,
    /// stopped and ready for its review.
    fn stopped_scan<P: PolkitAuthority>(svc: &Manager3Service<P>, owner: &PeerIdentity) -> String {
        let sid = svc
            .start_enrollment(owner, owner.uid, "alice")
            .expect("start");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let reply = svc.poll_progress(owner, &sid).expect("poll");
            if reply.has_progress && reply.progress.frames_accepted >= 3 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the scan gathered nothing"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        svc.stop_enrollment(owner, &sid).expect("stop");
        sid
    }

    fn seeded_profile(uid: u32, id: &str) -> namtor_store::ProfileRecord {
        namtor_store::ProfileRecord {
            profile_id: namtor_store::ProfileId(id.into()),
            display_name: "from an earlier run".into(),
            enabled: true,
            uid,
            model_id: "sface_2021dec".into(),
            created_at_us: 1,
            schema_version: 1,
            last_used_us: 0,
            extrinsics: None,
        }
    }

    /// Issue #66. A scan stopped before it had gathered enough is not ready
    /// to save; the review says so and the settings app greys Save out. The
    /// daemon did not check, and saved it as an enabled profile with no
    /// templates in it: a profile in the list that looks enrolled and can
    /// never match.
    #[test]
    fn v3_a_scan_that_is_not_ready_is_refused_and_nothing_is_stored() {
        let (_dir, store) = store_on_disk();
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            Arc::clone(&store),
            // One frame, and three are needed.
            Box::new(|| Ok(Box::new(InstantSource3::new(1, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        std::thread::sleep(std::time::Duration::from_millis(300));
        svc.stop_enrollment(&owner, &sid).expect("stop");
        let review = svc.review_enrollment(&owner, &sid).expect("review");
        assert!(!review.ready_to_save, "fixture: one frame is not enough");

        let refused = svc.commit_profile(&owner, &sid);

        assert!(
            matches!(refused, Err(Manager3ApiError::State(_))),
            "a scan that is not ready must be refused, got {refused:?}"
        );
        assert!(
            store.list_profiles(1000).unwrap().is_empty(),
            "and nothing may have been stored"
        );
        // The scan is still there to be resumed or discarded.
        svc.cancel_enrollment(&owner, &sid)
            .expect("the session survives the refusal");
    }

    /// Issue #53. Sessions are counted from 1 again by every daemon, and a
    /// profile used to be named after its session: the first scan after a
    /// restart was refused by the store as "exists", after the capture was
    /// over.
    #[test]
    fn v3_commit_is_not_refused_for_a_profile_an_earlier_daemon_left_behind() {
        let (_dir, store) = store_on_disk();
        let svc = svc3_over(Arc::clone(&store));
        let owner = peer(1000);
        let sid = stopped_scan(&svc, &owner);
        // What the same session number was saved as by an earlier daemon.
        let earlier = format!("profile-{sid}");
        store
            .create_profile(1000, seeded_profile(1000, &earlier), Vec::new())
            .expect("seed the earlier profile");

        let saved = svc.commit_profile(&owner, &sid).expect("the scan is saved");

        assert_ne!(saved, earlier);
        let ids: Vec<String> = store
            .list_profiles(1000)
            .unwrap()
            .into_iter()
            .map(|p| p.profile.profile_id.0)
            .collect();
        assert_eq!(ids.len(), 2, "both profiles are there: {ids:?}");
        assert!(ids.contains(&earlier) && ids.contains(&saved), "{ids:?}");
    }

    /// A profile id is `profile-` and eight hex digits, drawn at random: it
    /// says nothing about the session it came from and does not repeat.
    #[test]
    fn v3_profile_ids_are_random_and_of_one_shape() {
        let (_dir, store) = store_on_disk();
        let svc = svc3_over(store);
        let owner = peer(1000);

        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 {
            let sid = stopped_scan(&svc, &owner);
            let id = svc.commit_profile(&owner, &sid).expect("saved");
            let digits = id
                .strip_prefix("profile-")
                .unwrap_or_else(|| panic!("{id} does not start with profile-"));
            assert_eq!(digits.len(), 8, "{id}");
            assert!(
                digits
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{id}"
            );
            assert!(!id.contains(&sid), "{id} is named after its session {sid}");
            assert!(seen.insert(id.clone()), "{id} was handed out twice");
        }
    }

    /// An id that happens to be taken is not the user's problem: another is
    /// drawn.
    #[test]
    fn v3_commit_draws_another_id_when_the_first_is_taken() {
        let (_dir, store) = store_on_disk();
        let refusing = RefusingStore::id_taken(Arc::clone(&store), 1);
        let svc = svc3_over(refusing);
        let owner = peer(1000);
        let sid = stopped_scan(&svc, &owner);

        let saved = svc
            .commit_profile(&owner, &sid)
            .expect("saved under another id");

        let stored = store.list_profiles(1000).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].profile.profile_id.0, saved);
        assert!(!stored[0].templates.is_empty(), "with its templates");
    }

    /// A save the store refuses must not cost the scan: the session is still
    /// there, still stopped, and Save can be pressed again.
    #[test]
    fn v3_a_commit_the_store_refuses_leaves_the_scan_to_be_saved_again() {
        let (_dir, store) = store_on_disk();
        let refusing = RefusingStore::disk_full(Arc::clone(&store), 1);
        let svc = svc3_over(refusing);
        let owner = peer(1000);
        let sid = stopped_scan(&svc, &owner);

        let refused = svc.commit_profile(&owner, &sid).unwrap_err();
        assert!(
            matches!(refused, Manager3ApiError::State(ref why) if why.contains("no space left")),
            "got {refused:?}"
        );
        assert!(store.list_profiles(1000).unwrap().is_empty());

        // Still reviewable, with what it had gathered.
        let review = svc
            .review_enrollment(&owner, &sid)
            .expect("the session is still there to be reviewed");
        assert!(review.ready_to_save, "{review:?}");
        assert!(review.frames_accepted >= 3, "{review:?}");

        let saved = svc.commit_profile(&owner, &sid).expect("the second save");
        let stored = store.list_profiles(1000).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].profile.profile_id.0, saved);
        assert!(
            !stored[0].templates.is_empty(),
            "the templates survived the refused save"
        );
        assert_eq!(svc.session_uid(&sid), None, "saved: the session is over");
    }

    /// ... or the scan discarded, or capturing taken up again.
    #[test]
    fn v3_after_a_refused_commit_the_scan_can_be_resumed_or_discarded() {
        let (_dir, store) = store_on_disk();
        let svc = svc3_over(RefusingStore::disk_full(Arc::clone(&store), 2));
        let owner = peer(1000);
        let sid = stopped_scan(&svc, &owner);
        svc.commit_profile(&owner, &sid).unwrap_err();

        svc.resume_enrollment(&owner, &sid)
            .expect("capturing can go on");
        wait_for_preview(&svc, &owner, &sid);
        svc.stop_enrollment(&owner, &sid).expect("stop");
        svc.commit_profile(&owner, &sid).unwrap_err();

        svc.cancel_enrollment(&owner, &sid).expect("discard");
        assert_eq!(svc.session_uid(&sid), None);
        assert!(store.list_profiles(1000).unwrap().is_empty());
        svc.start_enrollment(&owner, 1000, "alice")
            .expect("the user is free to start again");
    }

    // ---- A session whose worker has exited (issue #62) ----

    /// Wait until the worker of `session` has ended on its own. A session
    /// with no camera behind it loses its worker on the first pump.
    fn wait_until_the_worker_is_gone<P: PolkitAuthority>(svc: &Manager3Service<P>, session: &str) {
        let status = lock(&svc.sessions)
            .get(session)
            .expect("the session is registered")
            .status
            .clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !status.has_exited() {
            assert!(
                std::time::Instant::now() < deadline,
                "the worker of a session without a camera never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn v3_a_session_whose_worker_has_exited_can_be_cancelled() {
        let svc = new_svc3();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_until_the_worker_is_gone(&svc, &sid);

        svc.cancel_enrollment(&owner, &sid)
            .expect("cancel does not need the worker");

        assert_eq!(svc.session_uid(&sid), None, "the session is gone");
        svc.start_enrollment(&owner, 1000, "alice")
            .expect("and its user is no longer busy");
    }

    /// Every other step that finds the worker gone says why it went and
    /// takes the session with it: there is nothing left to stop, review,
    /// resume or save.
    #[test]
    fn v3_a_step_that_finds_the_worker_gone_reports_why_and_ends_the_session() {
        type Step = fn(&Manager3Service<StubPolkit>, &PeerIdentity, &str) -> Manager3ApiError;
        let steps: [(&str, Step); 4] = [
            ("stop", |svc, peer, sid| {
                svc.stop_enrollment(peer, sid).unwrap_err()
            }),
            ("resume", |svc, peer, sid| {
                svc.resume_enrollment(peer, sid).unwrap_err()
            }),
            ("review", |svc, peer, sid| {
                svc.review_enrollment(peer, sid).unwrap_err()
            }),
            ("commit", |svc, peer, sid| {
                svc.commit_profile(peer, sid).unwrap_err()
            }),
        ];
        for (name, step) in steps {
            let svc = new_svc3();
            let owner = peer(1000);
            let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
            wait_until_the_worker_is_gone(&svc, &sid);

            let err = step(&svc, &owner, &sid);

            assert!(
                matches!(err, Manager3ApiError::State(ref why) if why.contains("no capture source")),
                "{name}: the worker's own reason must reach the caller, got {err:?}"
            );
            assert_eq!(svc.session_uid(&sid), None, "{name}: session left behind");
            let again = step(&svc, &owner, &sid);
            assert!(
                matches!(again, Manager3ApiError::SessionNotFound(_)),
                "{name}: got {again:?}"
            );
        }
    }

    /// A worker can be gone without having said why: it ended between the
    /// look at what it had queued and the command. Finding that out while
    /// the worker registry is locked, and then locking it again to take the
    /// session off the books, hung the thread that answers every client.
    #[test]
    fn v3_a_worker_that_went_without_a_word_ends_the_session_and_the_call_returns() {
        let svc = Arc::new(new_svc3_with_sources());
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);
        // The worker ends, and leaves nothing in its queue to say so.
        lock(&svc.workers)
            .send_command(1000, WorkerCommand::Shutdown)
            .expect("the worker is there");
        wait_until_the_worker_is_gone(&svc, &sid);

        let (answered_tx, answered) = std::sync::mpsc::channel();
        let asking = {
            let (svc, owner, sid) = (Arc::clone(&svc), owner.clone(), sid.clone());
            std::thread::spawn(move || {
                let _ = answered_tx.send(svc.stop_enrollment(&owner, &sid));
            })
        };
        let answer = answered.recv_timeout(std::time::Duration::from_secs(5));

        assert!(
            matches!(answer, Ok(Err(Manager3ApiError::State(_)))),
            "the call must come back and say the session has ended, got {answer:?}"
        );
        asking.join().expect("the asking thread");
        assert_eq!(svc.session_uid(&sid), None);
    }

    /// Nobody has to look at a dead session for it to stop counting: the
    /// next enrollment for its user starts.
    #[test]
    fn v3_a_dead_session_does_not_keep_its_user_busy() {
        let svc = new_svc3();
        let owner = peer(1000);
        let dead = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_until_the_worker_is_gone(&svc, &dead);

        let next = svc
            .start_enrollment(&owner, 1000, "alice")
            .expect("a dead session is not an enrollment in progress");

        assert_ne!(next, dead);
        assert_eq!(svc.session_uid(&dead), None);
    }

    /// And it does not hold the camera: a recognition test runs.
    #[test]
    fn recognize_is_not_busy_for_a_session_whose_worker_has_exited() {
        let (svc, polkit, asked) = recognition_svc(Ok(recognised()));
        let alice = unlocked(&polkit, 1000);
        let dead = svc.start_enrollment(&alice, 1000, "alice").expect("start");
        wait_until_the_worker_is_gone(&svc, &dead);

        svc.recognize(&alice, 1000)
            .expect("a dead session has let go of the camera");

        assert_eq!(*asked.lock().unwrap(), [1000]);
        assert_eq!(svc.session_uid(&dead), None);
    }

    // ---- A scan nobody is watching (issue #57) ----

    /// A session on a camera that never runs out, which stops capturing
    /// when nobody has looked at it for `limit`. Returns the service and
    /// whether the camera is streaming.
    fn svc3_unwatched_after(
        limit: std::time::Duration,
    ) -> (
        Manager3Service<StubPolkit>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let streaming = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let for_camera = Arc::clone(&streaming);
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                Ok(Box::new(StreamingCamera {
                    streaming: Arc::clone(&for_camera),
                }))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        )
        .with_unwatched_limit(limit);
        (svc, streaming)
    }

    /// Issue #59: a stopped session gives the camera up, so `ResumeEnrollment`
    /// can find it taken by an authentication. The client must be told that
    /// under the name it already knows from `StartEnrollment`, not as a
    /// `State` error whose English it would have to read, and the session
    /// must still be there to resume a moment later.
    #[test]
    fn v3_resume_reports_a_busy_camera_as_its_own_condition() {
        /// A camera that cannot be started while `busy` says so.
        struct Contended {
            busy: Arc<std::sync::atomic::AtomicBool>,
            inner: StreamingCamera,
        }
        impl namtor_capture::source::CaptureSource for Contended {
            fn caps(&self) -> namtor_capture::source::SourceCaps {
                self.inner.caps()
            }
            fn start(&mut self) -> Result<(), namtor_capture::source::CaptureError> {
                if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(namtor_capture::source::CaptureError::Busy(
                        "in use by another program (V4L2 VIDIOC_REQBUFS returned EBUSY)".into(),
                    ));
                }
                self.inner.start()
            }
            fn next_frame(
                &mut self,
            ) -> Result<Option<namtor_capture::frame::Frame>, namtor_capture::source::CaptureError>
            {
                self.inner.next_frame()
            }
            fn stop(&mut self) {
                self.inner.stop();
            }
        }

        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let for_camera = Arc::clone(&busy);
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                Ok(Box::new(Contended {
                    busy: Arc::clone(&for_camera),
                    inner: StreamingCamera {
                        streaming: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                    },
                }))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        svc.stop_enrollment(&owner, &sid).expect("stop");

        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = svc.resume_enrollment(&owner, &sid).unwrap_err();
        assert!(
            matches!(err, Manager3ApiError::CameraBusy(ref m) if m.contains("EBUSY")),
            "unexpected error {err:?}"
        );
        let wire: Manager3DBusError = err.into();
        assert_eq!(
            zbus::DBusError::name(&wire).as_str(),
            "org.namtor.Error.CameraBusy"
        );
        // The session is still there, stopped, with what it gathered.
        svc.review_enrollment(&owner, &sid)
            .expect("a refused resume leaves the session reviewable");

        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        svc.resume_enrollment(&owner, &sid)
            .expect("resume once the camera is free");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// A camera that never runs out and says whether it is streaming.
    struct StreamingCamera {
        streaming: Arc<std::sync::atomic::AtomicBool>,
    }

    impl namtor_capture::source::CaptureSource for StreamingCamera {
        fn caps(&self) -> namtor_capture::source::SourceCaps {
            namtor_capture::source::SourceCaps {
                spectrum: namtor_capture::source::Spectrum::Ir,
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), namtor_capture::source::CaptureError> {
            self.streaming
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn next_frame(
            &mut self,
        ) -> Result<Option<namtor_capture::frame::Frame>, namtor_capture::source::CaptureError>
        {
            if !self.streaming.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(namtor_capture::source::CaptureError::NotStarted);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            Ok(Some(namtor_capture::frame::Frame {
                data: vec![120; 64],
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 8,
                height: 8,
                ts_mono: std::time::Duration::from_millis(0),
                sof: None,
                emitter: namtor_capture::frame::EmitterState::On,
                quality: None,
            }))
        }
        fn stop(&mut self) {
            self.streaming
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Poll `condition` until it holds or `within` has passed.
    fn eventually(within: std::time::Duration, condition: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + within;
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        condition()
    }

    /// The limit a session may go unwatched in these tests, and how long
    /// they watch one to show that watching keeps it going: several limits.
    const UNWATCHED: std::time::Duration = std::time::Duration::from_millis(400);
    const WATCHED_FOR: std::time::Duration = std::time::Duration::from_millis(1600);

    /// The production limit leaves the settings app room: ten of its
    /// progress polls, fifty of its preview polls.
    #[test]
    fn the_unwatched_limit_is_several_seconds_and_what_a_service_starts_with() {
        assert!(UNWATCHED_LIMIT >= std::time::Duration::from_millis(500) * 6);
        assert!(UNWATCHED_LIMIT <= std::time::Duration::from_secs(15));
        assert_eq!(new_svc3().unwatched_limit, UNWATCHED_LIMIT);
    }

    /// A scan whose owner stops asking stops capturing: the camera is off,
    /// the session is still there, and the next thing its owner reads says
    /// what happened.
    #[test]
    fn v3_a_scan_nobody_asks_about_stops_capturing_and_says_so() {
        let (svc, streaming) = svc3_unwatched_after(UNWATCHED);
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);
        let seen = svc
            .poll_progress(&owner, &sid)
            .expect("poll")
            .progress
            .frames_seen;

        // The owner goes quiet.
        assert!(
            eventually(std::time::Duration::from_secs(5), || !streaming
                .load(std::sync::atomic::Ordering::SeqCst)),
            "the camera stayed on with nobody watching"
        );

        // The camera is off a moment before the worker says so.
        assert!(
            eventually(std::time::Duration::from_secs(2), || {
                svc.poll_progress(&owner, &sid)
                    .is_ok_and(|reply| reply.progress.phase == "stopped")
            }),
            "a scan that was stopped never said so"
        );
        // Asking does not start it again, and it says it is stopped every
        // time it is asked.
        for _ in 0..2 {
            let reply = svc.poll_progress(&owner, &sid).expect("still a session");
            assert!(reply.has_progress, "a stopped session has that to say");
            assert_eq!(reply.progress.phase, "stopped");
            assert!(
                reply.progress.frames_seen >= seen,
                "with the numbers it had: {:?}",
                reply.progress
            );
        }
        assert!(!streaming.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(svc.preview_frame(&owner, &sid).expect("owner"), None);

        // What it gathered is there to be reviewed, and it can go on.
        let review = svc.review_enrollment(&owner, &sid).expect("review");
        assert!(review.frames_accepted > 0, "{review:?}");
        svc.resume_enrollment(&owner, &sid).expect("resume");
        wait_for_preview(&svc, &owner, &sid);
        let reply = svc.poll_progress(&owner, &sid).expect("poll");
        assert_eq!(reply.progress.phase, "capturing");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// Not a limit on the scan: one that is being asked about runs for as
    /// long as it is asked about. Asking for progress is enough.
    #[test]
    fn v3_a_scan_whose_owner_polls_progress_goes_on() {
        let (svc, streaming) = svc3_unwatched_after(UNWATCHED);
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");

        let until = std::time::Instant::now() + WATCHED_FOR;
        while std::time::Instant::now() < until {
            let reply = svc.poll_progress(&owner, &sid).expect("poll");
            assert_eq!(reply.progress.phase, "capturing");
            std::thread::sleep(std::time::Duration::from_millis(40));
        }

        assert!(
            streaming.load(std::sync::atomic::Ordering::SeqCst),
            "a scan that was polled all along was stopped"
        );
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
        assert!(
            !streaming.load(std::sync::atomic::Ordering::SeqCst),
            "cancelled: the camera is off"
        );
    }

    /// And so is asking for the picture.
    #[test]
    fn v3_a_scan_whose_owner_asks_for_the_preview_goes_on() {
        let (svc, streaming) = svc3_unwatched_after(UNWATCHED);
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");

        let until = std::time::Instant::now() + WATCHED_FOR;
        while std::time::Instant::now() < until {
            svc.preview_frame(&owner, &sid).expect("the owner may ask");
            std::thread::sleep(std::time::Duration::from_millis(40));
        }

        assert!(
            streaming.load(std::sync::atomic::Ordering::SeqCst),
            "a scan that was looked at all along was stopped"
        );
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// It is the owner's asking that counts. Root may poll any session; a
    /// scan does not go on because somebody else is curious about it.
    #[test]
    fn v3_somebody_else_asking_about_a_scan_does_not_keep_it_going() {
        let (svc, streaming) = svc3_unwatched_after(UNWATCHED);
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);
        let somebody_else = peer(0);

        let stopped = eventually(std::time::Duration::from_secs(5), || {
            svc.poll_progress(&somebody_else, &sid)
                .expect("root may ask");
            !streaming.load(std::sync::atomic::Ordering::SeqCst)
        });

        assert!(stopped, "polled by another connection, it went on");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// A session stopped by its owner reads the same way as one stopped for
    /// being unwatched: the phase is what the session is in.
    #[test]
    fn v3_a_stopped_session_says_it_is_stopped_when_polled() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = stopped_scan(&svc, &owner);

        let reply = svc.poll_progress(&owner, &sid).expect("poll");

        assert!(reply.has_progress);
        assert_eq!(reply.progress.phase, "stopped");
        assert!(reply.progress.frames_accepted >= 3, "{:?}", reply.progress);
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// Resuming a session that is capturing is not an error: its owner may
    /// not know that it never stopped. (It used to be answered with the
    /// event that ends the session at the next poll.)
    #[test]
    fn v3_resuming_a_scan_that_is_capturing_changes_nothing() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        svc.resume_enrollment(&owner, &sid).expect("resume");

        let reply = svc.poll_progress(&owner, &sid).expect("still a session");
        assert_eq!(reply.progress.phase, "capturing");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// A step the session is in no state for is refused, and the session
    /// stays as it is.
    #[test]
    fn v3_a_step_out_of_turn_is_refused_and_the_session_stays() {
        let svc = new_svc3_with_sources();
        let owner = peer(1000);
        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        wait_for_preview(&svc, &owner, &sid);

        // Capturing: there is nothing to review or to save yet.
        let review = svc.review_enrollment(&owner, &sid).unwrap_err();
        assert!(matches!(review, Manager3ApiError::State(_)), "{review:?}");
        let commit = svc.commit_profile(&owner, &sid).unwrap_err();
        assert!(matches!(commit, Manager3ApiError::State(_)), "{commit:?}");

        svc.poll_progress(&owner, &sid)
            .expect("the session is still there");
        svc.stop_enrollment(&owner, &sid)
            .expect("and can be stopped");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    // ---- Unlocking (issues #56, #58) ----

    /// A refusal and "nobody could ask" are told apart: after the first
    /// there is a password to type again, after the second there is not.
    #[test]
    fn unlock_tells_a_refusal_from_nobody_to_ask() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit, store);

        let refused = svc.unlock(&peer(2000)).unwrap_err();
        assert!(
            matches!(refused, Manager3ApiError::Denied { .. }),
            "got {refused:?}"
        );

        let nobody = svc.unlock(&peer(3000)).unwrap_err();
        assert!(
            matches!(nobody, Manager3ApiError::UnlockUnavailable(ref why)
                if why == NobodyToAsk::NoAgent.detail()),
            "got {nobody:?}"
        );
        let wire: Manager3DBusError = nobody.into();
        assert_eq!(
            zbus::DBusError::name(&wire).as_str(),
            contract::error_access::UNLOCK_UNAVAILABLE,
            "the name the clients switch on"
        );
        assert_eq!(
            contract::error_access::UNLOCK_UNAVAILABLE,
            "org.namtor.Error.UnlockUnavailable"
        );
    }

    /// The words a caller is told are fixed; what polkit said stays in the
    /// journal.
    #[test]
    fn the_reasons_nobody_could_be_asked_are_fixed_words() {
        let reasons = [
            NobodyToAsk::NoAgent,
            NobodyToAsk::NoPolkit,
            NobodyToAsk::TimedOut,
            NobodyToAsk::Withdrawn,
        ];
        let said: std::collections::HashSet<&str> = reasons.iter().map(|r| r.detail()).collect();
        assert_eq!(said.len(), reasons.len(), "one sentence per reason");
        assert_eq!(
            NobodyToAsk::NoAgent.detail(),
            "no authentication agent is running in this session"
        );
        assert_eq!(NobodyToAsk::NoPolkit.detail(), "polkit could not be asked");
        assert_eq!(
            NobodyToAsk::TimedOut.detail(),
            "the password dialog was not answered in time"
        );
    }

    /// A yes is remembered for the caller, under the name of the question
    /// that was asked for it.
    #[test]
    fn an_unlock_that_is_granted_is_remembered_for_the_caller() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);
        let alice = peer(1000);

        let pending = svc
            .begin_unlock(&alice)
            .expect("let through")
            .expect("somebody has to be asked");
        assert!(
            polkit.unlock_requests.lock().unwrap().is_empty(),
            "nobody is asked until the request is finished"
        );
        svc.finish_unlock(pending).expect("granted");

        assert_eq!(
            polkit.remembered.lock().unwrap().as_slice(),
            std::slice::from_ref(&alice.bus_name)
        );
        assert!(lock(&svc.pending_unlocks).is_empty());
        // Unlocked: there is nothing more to ask for, and nobody is asked.
        assert!(svc.begin_unlock(&alice).expect("unlocked").is_none());
        assert_eq!(polkit.unlock_requests.lock().unwrap().len(), 1);
    }

    /// One dialog per caller: a second request while the first waits is
    /// refused at once, as a state of the daemon and not as a user's no.
    #[test]
    fn a_caller_with_an_unlock_waiting_is_not_given_a_second_one() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);
        let alice = peer(1000);
        let waiting = svc
            .begin_unlock(&alice)
            .expect("let through")
            .expect("to be asked");

        let second = svc.begin_unlock(&alice).unwrap_err();
        assert!(
            matches!(second, Manager3ApiError::State(_)),
            "got {second:?}"
        );
        let blocking = svc.unlock(&alice).unwrap_err();
        assert!(
            matches!(blocking, Manager3ApiError::State(_)),
            "got {blocking:?}"
        );
        assert!(
            polkit.unlock_requests.lock().unwrap().is_empty(),
            "and polkit was not asked for it"
        );

        // Once the first is answered the caller may ask again.
        svc.abandon_unlock(waiting);
        svc.unlock(&alice).expect("free to ask again");
    }

    /// A handful of dialogs over all callers.
    #[test]
    fn no_more_unlocks_wait_than_the_cap_allows() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit, store);
        let callers: Vec<PeerIdentity> = (0..=MAX_PENDING_UNLOCKS as u32)
            .map(|n| PeerIdentity::for_testing(1000, format!(":1.{}", 500 + n)))
            .collect();

        let mut waiting: Vec<PendingUnlock> = callers[..MAX_PENDING_UNLOCKS]
            .iter()
            .map(|caller| {
                svc.begin_unlock(caller)
                    .expect("room")
                    .expect("to be asked")
            })
            .collect();
        let one_more = svc.begin_unlock(&callers[MAX_PENDING_UNLOCKS]).unwrap_err();
        assert!(
            matches!(one_more, Manager3ApiError::State(_)),
            "got {one_more:?}"
        );

        // A place that is given up can be taken.
        svc.abandon_unlock(waiting.pop().expect("one that waits"));
        svc.begin_unlock(&callers[MAX_PENDING_UNLOCKS])
            .expect("room again")
            .expect("to be asked");
    }

    /// A caller that leaves the bus while its dialog is up: the question is
    /// withdrawn, and a yes that arrives afterwards unlocks nobody.
    #[test]
    fn a_caller_that_leaves_has_its_unlock_withdrawn_and_is_not_remembered() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);
        let alice = peer(1000);
        let pending = svc
            .begin_unlock(&alice)
            .expect("let through")
            .expect("to be asked");

        svc.handle_disconnect_by_bus_name(&alice.bus_name);

        assert_eq!(
            polkit.cancelled.lock().unwrap().as_slice(),
            std::slice::from_ref(&pending.request),
            "the question was withdrawn by its name"
        );
        assert_eq!(
            polkit.forgotten.lock().unwrap().as_slice(),
            std::slice::from_ref(&alice.bus_name)
        );

        // The yes was already on its way.
        let late = svc.finish_unlock(pending).unwrap_err();
        assert!(
            matches!(late, Manager3ApiError::UnlockUnavailable(_)),
            "got {late:?}"
        );
        assert!(
            polkit.remembered.lock().unwrap().is_empty(),
            "a name that has left the bus was remembered"
        );
        // And the name the question was asked under is the one that was
        // withdrawn.
        assert_eq!(
            *polkit.questions.lock().unwrap(),
            *polkit.cancelled.lock().unwrap()
        );
    }

    /// A caller that leaves with nothing waiting has nothing withdrawn.
    #[test]
    fn a_caller_that_leaves_with_no_unlock_waiting_has_nothing_withdrawn() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);

        svc.handle_disconnect_by_bus_name(":1.42");

        assert!(polkit.cancelled.lock().unwrap().is_empty());
    }

    /// When the service stops, what its clients left with it goes: the
    /// dialogs that are up and the scans that are running.
    #[test]
    fn shutdown_withdraws_every_waiting_unlock_and_ends_every_session() {
        let polkit = RecordingPolkit::default();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            polkit.clone(),
            store,
            Box::new(|| Ok(Box::new(ReplaySource3::new(10_000, 120)))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let alice = peer(1000);
        svc.unlock(&alice).expect("unlock");
        let sid = svc.start_enrollment(&alice, 1000, "alice").expect("start");
        let bob = PeerIdentity::for_testing(1000, ":1.77".into());
        let waiting = svc
            .begin_unlock(&bob)
            .expect("let through")
            .expect("to be asked");

        let (ended, stuck) = svc.shutdown();

        assert_eq!((ended, stuck), (1, 0));
        assert_eq!(svc.session_uid(&sid), None);
        assert_eq!(
            polkit.cancelled.lock().unwrap().as_slice(),
            std::slice::from_ref(&waiting.request)
        );
        assert!(lock(&svc.pending_unlocks).is_empty());
    }

    // ---- Hardening (issue #58) ----

    /// A caller that has not unlocked learns nothing about sessions: it is
    /// challenged for an id that names one and for an id that names none.
    #[test]
    fn v3_a_locked_caller_is_challenged_whether_or_not_the_session_exists() {
        let polkit = SystemPolkit::for_testing();
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new(polkit.clone(), store);
        let owner = unlocked(&polkit, 1000);
        let live = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        let locked = PeerIdentity::for_testing(1000, ":1.77".into());

        for session in [live.as_str(), "sess3-999999999"] {
            let answers = [
                ("stop", svc.stop_enrollment(&locked, session).err()),
                ("resume", svc.resume_enrollment(&locked, session).err()),
                (
                    "review",
                    svc.review_enrollment(&locked, session).map(|_| ()).err(),
                ),
                (
                    "poll",
                    svc.poll_progress(&locked, session).map(|_| ()).err(),
                ),
                (
                    "commit",
                    svc.commit_profile(&locked, session).map(|_| ()).err(),
                ),
                ("cancel", svc.cancel_enrollment(&locked, session).err()),
                (
                    "preview",
                    svc.preview_frame(&locked, session).map(|_| ()).err(),
                ),
            ];
            for (method, answer) in answers {
                assert!(
                    matches!(answer, Some(Manager3ApiError::Challenge(_))),
                    "{method}({session}): got {answer:?}"
                );
            }
        }
        assert_eq!(
            svc.session_uid(&live),
            Some(1000),
            "and it has changed nothing"
        );
    }

    /// What a caller sends as a session id is not sent back to it at any
    /// length, nor with whatever it put in it.
    #[test]
    fn v3_a_session_id_that_is_none_of_ours_is_not_echoed() {
        let svc = new_svc3();
        let root = peer(0);
        let long = "s".repeat(100_000);
        let escapes = "sess3-\u{1b}[31mred";

        for junk in [long.as_str(), escapes, "", "sess3-", "sess3-12x"] {
            let answers = [
                svc.stop_enrollment(&root, junk).err(),
                svc.resume_enrollment(&root, junk).err(),
                svc.review_enrollment(&root, junk).map(|_| ()).err(),
                svc.poll_progress(&root, junk).map(|_| ()).err(),
                svc.commit_profile(&root, junk).map(|_| ()).err(),
                svc.cancel_enrollment(&root, junk).err(),
                svc.preview_frame(&root, junk).map(|_| ()).err(),
            ];
            for answer in answers {
                let err = answer.expect("no such session");
                assert!(
                    matches!(err, Manager3ApiError::SessionNotFound(_)),
                    "got {err:?}"
                );
                let said = err.to_string();
                assert!(said.len() < 100, "{} bytes came back", said.len());
                assert!(!said.contains('\u{1b}'), "{said:?}");
                if !junk.is_empty() {
                    assert!(!said.contains(junk), "{said:?}");
                }
            }
        }

        // An id of the right shape that names nothing is told so by name:
        // that is what a client's own stale id looks like.
        let stale = svc.review_enrollment(&root, "sess3-123456").unwrap_err();
        assert!(
            matches!(stale, Manager3ApiError::SessionNotFound(ref id) if id == "sess3-123456"),
            "got {stale:?}"
        );
    }

    /// The name of a profile is bounded and plain, as on the v1 interface,
    /// and a name that is not starts nothing: no session, no camera.
    #[test]
    fn v3_start_enrollment_refuses_a_name_that_is_empty_too_long_or_not_plain_text() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let opened = Arc::new(AtomicUsize::new(0));
        let opens = Arc::clone(&opened);
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(ReplaySource3::new(10_000, 120)))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);
        let long = "n".repeat(100_000);

        for name in ["", long.as_str(), "two\nlines", "bell\u{7}", "esc\u{1b}[2J"] {
            let err = svc.start_enrollment(&owner, 1000, name).unwrap_err();
            assert!(matches!(err, Manager3ApiError::State(_)), "got {err:?}");
            let said = err.to_string();
            assert!(said.len() < 100, "{} bytes came back", said.len());
            if !name.is_empty() {
                assert!(!said.contains(name), "{said:?}");
            }
        }
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "the camera was not touched"
        );
        assert!(lock(&svc.sessions).is_empty());

        // The longest name allowed, and one in another script, are names.
        let longest = "n".repeat(128);
        let sid = svc
            .start_enrollment(&owner, 1000, &longest)
            .expect("128 characters are allowed");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
        let sid = svc
            .start_enrollment(&owner, 1000, "Åsa Öberg 顔")
            .expect("letters of any script");
        svc.cancel_enrollment(&owner, &sid).expect("cancel");
    }

    /// Issue #59, trigger B: a second `StartEnrollment` for a user who is
    /// already scanning used to open the camera before it was told the user
    /// was busy, and the failed open switched the running scan's emitter off.
    #[test]
    fn v3_a_start_refused_as_busy_does_not_touch_the_camera() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let opened = Arc::new(AtomicUsize::new(0));
        let opens = Arc::clone(&opened);
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(ReplaySource3::new(10_000, 120)))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);
        let running = svc.start_enrollment(&owner, 1000, "alice").expect("start");
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        let second = svc.start_enrollment(&owner, 1000, "again").unwrap_err();

        assert!(
            matches!(second, Manager3ApiError::SessionBusy(1000)),
            "got {second:?}"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            1,
            "the refused start opened the camera"
        );
        svc.cancel_enrollment(&owner, &running).ok();
    }

    /// The embedder is loaded before the camera is opened: opening lights
    /// the emitter, and a model that loads slowly, or not at all, must not
    /// cost emitter time.
    #[test]
    fn v3_start_enrollment_loads_the_embedder_before_it_opens_the_camera() {
        let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let (camera, embedder) = (Arc::clone(&order), Arc::clone(&order));
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                camera.lock().unwrap().push("camera");
                Ok(Box::new(ReplaySource3::new(10_000, 120)))
            }),
            Box::new(move || {
                embedder.lock().unwrap().push("embedder");
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        );
        let owner = peer(1000);

        let sid = svc.start_enrollment(&owner, 1000, "alice").expect("start");

        assert_eq!(*order.lock().unwrap(), ["embedder", "camera"]);
        svc.cancel_enrollment(&owner, &sid).ok();
    }

    #[test]
    fn v3_an_embedder_that_does_not_load_leaves_the_camera_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let opened = Arc::new(AtomicUsize::new(0));
        let opens = Arc::clone(&opened);
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = Manager3Service::new_with_capture(
            StubPolkit,
            store,
            Box::new(move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(ReplaySource3::new(10_000, 120)))
            }),
            Box::new(|| Err(ApiError::State("model file is missing".into()))),
        );

        let err = svc
            .start_enrollment(&peer(1000), 1000, "alice")
            .unwrap_err();

        assert!(
            matches!(err, Manager3ApiError::State(ref why) if why.contains("model file")),
            "got {err:?}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 0, "the camera was opened");
    }

    #[test]
    fn v3_api_error_to_dbus_error_exhaustive() {
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::Denied { action: "x".into() }),
            Manager3DBusError::Denied(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::Challenge("x".into())),
            Manager3DBusError::Challenge(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::NotFound("x".into())),
            Manager3DBusError::NotFound(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::State("x".into())),
            Manager3DBusError::State(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::SessionBusy(42)),
            Manager3DBusError::SessionBusy(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::SessionNotFound("s".into())),
            Manager3DBusError::SessionNotFound(_)
        ));
        assert!(matches!(
            Manager3DBusError::from(Manager3ApiError::IncompatibleVersion {
                requested: 2,
                supported: 3
            }),
            Manager3DBusError::IncompatibleVersion(_)
        ));
    }
}
