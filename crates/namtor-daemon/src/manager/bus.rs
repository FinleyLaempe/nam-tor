// SPDX-License-Identifier: GPL-3.0-only
//! System-bus `org.namtor.Manager` service wiring (spec §9.1, plan task 9).
//!
//! Bridges the frozen wire contract ([`crate::manager::contract`]) and the
//! in-memory reference implementation ([`crate::dbus::ManagerService`]) to a
//! real zbus connection on the system bus.
//!
//! ## Lifecycle
//!
//! [`ManagerBusService::start_system`] connects to the system bus, serves
//! `/org/namtor/Manager`, and owns `org.namtor.Manager`. If the name is already
//! taken (duplicate owner), it logs and returns `Err` so the caller can exit
//! cleanly without disrupting the PAM socket path.
//!
//! [`ManagerBusService::monitor_disconnects`] starts the thread that notices
//! clients leaving the bus. Enrollments start only while it runs, and when it
//! ends the open ones end with it (issue #57).
//!
//! [`ManagerBusService::shutdown`] releases the bus name and closes the
//! connection, which also ends the monitor.
//!
//! ## Dispatch
//!
//! Every method of every interface is served from the connection's one
//! executor thread. A method that has to wait for something slow (a password
//! dialog, a recognition test) does its waiting on a thread of its own
//! ([`off_executor`]) and answers when that is done; the others are served
//! meanwhile.
//!
//! ## Peer identity
//!
//! Each method call resolves the caller's UID/PID via the bus daemon's
//! `GetConnectionCredentials` and builds a [`PeerIdentity`] for the polkit
//! check. Polkit authorisation is wired through [`SystemPolkit`].
//!
//! ## Privacy
//!
//! No biometric material crosses the manager interfaces. The
//! `no_biometrics_in_api_structs` test in [`crate::dbus`] and the
//! `privacy_scan_rejects_biometric_tokens` test in [`crate::manager::contract`]
//! guard the wire types and the contract XML.
//!
//! One thing that is a picture does cross the bus, on an interface of its
//! own: `org.namtor.Preview1` hands the connection that started an enrollment
//! session a small grey copy of the frame being measured, so that the person
//! in front of the camera can centre their face (issue #47). See
//! [`PreviewFrame`](crate::manager::session::PreviewFrame) for the terms.
//!
//! And one thing that is a match score, likewise on an interface of its own:
//! `org.namtor.Test1` tells a connection that has unlocked the manager how
//! similar its own user's face was in a recognition test it asked for (issue
//! #51). See [`crate::recognition_test`] for the terms.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use zbus::blocking::connection;
use zbus::fdo::DBusProxy;
use zbus::interface;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::Connection;

use crate::dbus::{
    EnrollmentProgress, ManagerDBusError, ManagerService, PeerIdentity, ProfileApi, ProfileInfo,
    ReviewOutcome, StatusReport, SystemPolkit,
};
use crate::manager::contract;
use crate::manager::dbus::{
    Manager2DBusError, Manager2Service, Manager3DBusError, Manager3Service, Manager3Signal, PamApi,
    PamSignal,
};

type Svc = ManagerService<SystemPolkit>;
type Svc2 = Manager2Service<SystemPolkit>;
type Svc3 = Manager3Service<SystemPolkit>;

/// Resolve a D-Bus caller's UID/Pid from the bus daemon's
/// `GetConnectionCredentials`. The `bus_name` (unique connection name
/// from the message header) is set by the bus daemon and not forgeable
/// by the peer — it is required as the polkit subject.
async fn resolve_peer_identity(
    conn: &Connection,
    header: &Header<'_>,
) -> Result<PeerIdentity, ManagerDBusError> {
    let sender = match header.sender() {
        Some(s) => s,
        None => return Err(ManagerDBusError::State("no sender on message".into())),
    };
    let bus_name =
        BusName::try_from(sender.as_str()).map_err(|e| ManagerDBusError::State(e.to_string()))?;
    let dbus = DBusProxy::new(conn).await.map_err(ManagerDBusError::ZBus)?;
    let creds = dbus
        .get_connection_credentials(bus_name)
        .await
        .map_err(|e| ManagerDBusError::ZBus(e.into()))?;
    let uid = caller_uid(&creds)?;
    let pid = creds.process_id().unwrap_or(0) as i32;
    Ok(PeerIdentity::from_bus(
        uid,
        pid,
        String::new(),
        sender.as_str().to_string(),
    ))
}

/// The uid the bus daemon reports for a caller.
///
/// root is trusted on its uid alone (it needs no unlock), so a caller whose
/// uid the bus did not report is turned away rather than given a default: the
/// default used to be 0.
fn caller_uid(creds: &zbus::fdo::ConnectionCredentials) -> Result<u32, ManagerDBusError> {
    creds
        .unix_user_id()
        .ok_or_else(|| ManagerDBusError::State("the bus reported no uid for the caller".into()))
}

/// Whether the disconnect monitor ([`ManagerBusService::monitor_disconnects`])
/// is running.
///
/// An enrollment belongs to the connection that started it and is ended when
/// that connection leaves the bus. The monitor is what notices, so while it
/// is not running no enrollment starts (issue #57): one whose client went
/// away would stay, and its user with it, "busy" for the life of the daemon.
#[derive(Clone, Default)]
struct MonitorRunning(Arc<AtomicBool>);

/// What `StartEnrollment` answers while the monitor is not running.
const NOT_MONITORED: &str =
    "enrollment is not available: the daemon cannot tell when a client leaves the bus";

impl MonitorRunning {
    fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set(&self, running: bool) {
        self.0.store(running, Ordering::SeqCst);
    }
}

/// zbus interface wrapper around [`ManagerService`].
///
/// Every method resolves the caller's credentials from the bus, delegates to
/// the inner [`ProfileApi`] impl, then drains and emits queued signals.
struct ManagerIface {
    svc: Arc<Svc>,
    monitor: MonitorRunning,
}

impl ManagerIface {
    fn new(svc: Arc<Svc>, monitor: MonitorRunning) -> Self {
        Self { svc, monitor }
    }

    async fn peer_identity(
        conn: &Connection,
        header: &Header<'_>,
    ) -> Result<PeerIdentity, ManagerDBusError> {
        resolve_peer_identity(conn, header).await
    }

    async fn emit_drained(emitter: &SignalEmitter<'_>, svc: &Svc) -> Result<(), ManagerDBusError> {
        for sig in svc.drain_signals() {
            match sig {
                crate::dbus::ManagerSignal::EnrollmentProgress(p) => {
                    let session = p.session_id.clone();
                    ManagerIfaceSignals::enrollment_progress(emitter, &session, &p)
                        .await
                        .map_err(ManagerDBusError::ZBus)?;
                }
                crate::dbus::ManagerSignal::EnrollmentCompleted {
                    session_id,
                    profile_id,
                } => {
                    ManagerIfaceSignals::enrollment_completed(emitter, &session_id, &profile_id)
                        .await
                        .map_err(ManagerDBusError::ZBus)?;
                }
                crate::dbus::ManagerSignal::ProfileChanged { uid, id } => {
                    ManagerIfaceSignals::profile_changed(emitter, uid, &id)
                        .await
                        .map_err(ManagerDBusError::ZBus)?;
                }
                crate::dbus::ManagerSignal::StatusChanged(status) => {
                    ManagerIfaceSignals::status_changed(emitter, &status)
                        .await
                        .map_err(ManagerDBusError::ZBus)?;
                }
            }
        }
        Ok(())
    }
}

#[interface(name = "org.namtor.Manager")]
impl ManagerIface {
    #[zbus(name = "ListProfiles")]
    async fn list_profiles(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<Vec<ProfileInfo>, ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .list_profiles(&peer)
            .map_err(ManagerDBusError::from)
    }

    #[zbus(name = "StartEnrollment")]
    async fn start_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        name: &str,
    ) -> Result<String, ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        if !self.monitor.get() {
            return Err(ManagerDBusError::State(NOT_MONITORED.into()));
        }
        let session = self
            .svc
            .start_enrollment(&peer, uid, name)
            .map_err(ManagerDBusError::from)?;
        // The monitor may have ended while the session was being set up,
        // and swept before the session was there to be swept.
        if !self.monitor.get() {
            self.svc.shutdown();
            return Err(ManagerDBusError::State(NOT_MONITORED.into()));
        }
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(session)
    }

    #[zbus(name = "CancelEnrollment")]
    async fn cancel_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .cancel_enrollment(&peer, session)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "CommitProfile")]
    async fn commit_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<String, ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        let profile = self
            .svc
            .commit_profile(&peer, session)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(profile)
    }

    #[zbus(name = "ReviewProfile")]
    async fn review_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        id: &str,
    ) -> Result<ReviewOutcome, ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        let outcome = self
            .svc
            .review_profile(&peer, uid, id)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(outcome)
    }

    #[zbus(name = "RenameProfile")]
    async fn rename_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        id: &str,
        name: &str,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .rename_profile(&peer, uid, id, name)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "EnableProfile")]
    async fn enable_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        id: &str,
        enabled: bool,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .enable_profile(&peer, uid, id, enabled)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "DeleteProfile")]
    async fn delete_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        id: &str,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .delete_profile(&peer, uid, id)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "MergeProfiles")]
    async fn merge_profiles(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        src: &str,
        dst: &str,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .merge_profiles(&peer, uid, src, dst)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "ReplaceProfile")]
    async fn replace_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        id: &str,
        name: &str,
    ) -> Result<(), ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc
            .replace_profile(&peer, uid, id, name)
            .map_err(ManagerDBusError::from)?;
        Self::emit_drained(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "GetStatus")]
    async fn get_status(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<StatusReport, ManagerDBusError> {
        let peer = Self::peer_identity(conn, &header).await?;
        self.svc.get_status(&peer).map_err(ManagerDBusError::from)
    }

    /// Read-only `ApiVersion` property (frozen v1).
    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        contract::API_VERSION
    }

    #[zbus(signal)]
    async fn enrollment_progress(
        emitter: &SignalEmitter<'_>,
        session: &str,
        progress: &EnrollmentProgress,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn enrollment_completed(
        emitter: &SignalEmitter<'_>,
        session: &str,
        profile: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn profile_changed(emitter: &SignalEmitter<'_>, uid: u32, id: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_changed(emitter: &SignalEmitter<'_>, status: &StatusReport)
        -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// v2 interface: org.namtor.Manager2
// ---------------------------------------------------------------------------

struct Manager2Iface {
    svc: Arc<Svc2>,
}

impl Manager2Iface {
    fn new(svc: Arc<Svc2>) -> Self {
        Self { svc }
    }

    async fn emit_drained_v2(
        emitter: &SignalEmitter<'_>,
        svc: &Svc2,
    ) -> Result<(), Manager2DBusError> {
        for sig in svc.drain_signals() {
            match sig {
                PamSignal::PamServicesChanged(services) => {
                    emitter
                        .pam_services_changed(&services)
                        .await
                        .map_err(Manager2DBusError::ZBus)?;
                }
                PamSignal::ProtectionStatusChanged(status) => {
                    emitter
                        .protection_status_changed(&status)
                        .await
                        .map_err(Manager2DBusError::ZBus)?;
                }
            }
        }
        Ok(())
    }
}

#[interface(name = "org.namtor.Manager2")]
impl Manager2Iface {
    #[zbus(name = "ListPamServices")]
    async fn list_pam_services(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<Vec<contract::PamServiceInfo>, Manager2DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        self.svc
            .list_pam_services(&peer)
            .map_err(Manager2DBusError::from)
    }

    #[zbus(name = "SetPamServiceEnabled")]
    async fn set_pam_service_enabled(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        service_id: &str,
        enabled: bool,
    ) -> Result<bool, Manager2DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        let ok = self
            .svc
            .set_pam_service_enabled(&peer, service_id, enabled)
            .map_err(Manager2DBusError::from)?;
        Self::emit_drained_v2(&emitter, &self.svc).await?;
        Ok(ok)
    }

    #[zbus(name = "GetProtectionStatus")]
    async fn get_protection_status(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<contract::ProtectionStatus, Manager2DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        self.svc
            .get_protection_status(&peer)
            .map_err(Manager2DBusError::from)
    }

    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        contract::API_VERSION_V2
    }

    #[zbus(signal)]
    async fn pam_services_changed(
        emitter: &SignalEmitter<'_>,
        services: &[contract::PamServiceInfo],
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn protection_status_changed(
        emitter: &SignalEmitter<'_>,
        status: &contract::ProtectionStatus,
    ) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// Access interface: org.namtor.Access1 (issue #43)
// ---------------------------------------------------------------------------

/// `org.namtor.Access1`: unlocking the manager for one connection.
///
/// It lives beside the versioned manager interfaces because their contracts
/// are frozen, and because it is about none of them in particular: one unlock
/// covers v1, v2 and v3 alike.
struct AccessIface {
    svc: Arc<Svc3>,
}

impl AccessIface {
    fn new(svc: Arc<Svc3>) -> Self {
        Self { svc }
    }
}

#[interface(name = "org.namtor.Access1")]
impl AccessIface {
    /// Ask the caller's user to authenticate as an administrator. Returns
    /// once the password dialog has been answered, with nothing on success.
    /// A success holds until the caller leaves the bus; root needs none.
    ///
    /// - `org.namtor.Error.Denied`: somebody decided, and the answer is no:
    ///   a wrong password, a dismissed dialog, a polkit rule that refuses.
    /// - `org.namtor.Error.UnlockUnavailable`: nobody could be asked: the
    ///   session has no authentication agent, polkit cannot be reached or
    ///   does not know the action, or the dialog was not answered in time.
    /// - `org.namtor.Error.State`: the caller already has a request waiting
    ///   for its answer, or too many are waiting; refused at once.
    ///
    /// The dialog is waited for on a thread of its own (issue #56): the
    /// method answers when the user has, and every other call is served
    /// meanwhile. If the caller leaves the bus first, the question is
    /// withdrawn and the dialog goes.
    #[zbus(name = "Unlock")]
    async fn unlock(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        // Refusals, and callers with nothing to ask for, are answered from
        // here: only a question for the user gets a thread.
        let Some(pending) = self
            .svc
            .begin_unlock(&peer)
            .map_err(Manager3DBusError::from)?
        else {
            return Ok(());
        };
        let svc = Arc::clone(&self.svc);
        let asking = pending.clone();
        match off_executor("namtor-unlock", move || svc.finish_unlock(asking)).await {
            Some(answer) => answer.map_err(Manager3DBusError::from),
            // The thread did not start, or did not get as far as an answer:
            // the caller must not be left with a request that waits for
            // ever and keeps it from asking again.
            None => {
                self.svc.abandon_unlock(pending);
                Err(Manager3DBusError::State(
                    "the unlock request could not be carried out".into(),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Preview interface: org.namtor.Preview1 (issue #47)
// ---------------------------------------------------------------------------

/// `org.namtor.Preview1`: the picture the person enrolling is shown.
///
/// The one place image data crosses the bus, and for that reason an interface
/// of its own rather than a method on a manager interface: what may and may
/// not be added here is a different question from what may be added there.
/// It has a method and no signal. A method reply goes to the caller alone; a
/// signal on the system bus goes to whoever listens.
struct PreviewIface {
    svc: Arc<Svc3>,
}

impl PreviewIface {
    fn new(svc: Arc<Svc3>) -> Self {
        Self { svc }
    }
}

#[interface(name = "org.namtor.Preview1")]
impl PreviewIface {
    /// The frame `session` is measuring: 8-bit grey, `width * height`
    /// samples row by row, neither side longer than 320. `0, 0, []` while
    /// the session has no frame, which is before its first one and whenever
    /// it is not capturing.
    ///
    /// Answered to the connection that started the session and to nobody
    /// else (`org.namtor.Error.Denied`), root on another connection included.
    #[zbus(name = "GetFrame", out_args("width", "height", "pixels"))]
    async fn get_frame(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        session: &str,
    ) -> Result<(u32, u32, Vec<u8>), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        let frame = self
            .svc
            .preview_frame(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Ok(match frame {
            // Taken out rather than copied a second time. The buffer goes to
            // zbus, which serialises it into the reply message and frees
            // both without clearing them: this copy, and the message's, are
            // not zeroized. What the daemon controls is cleared: the
            // session's own frame, when it is replaced or the session stops
            // capturing, and the emptied `PreviewFrame` here.
            Some(mut frame) => (frame.width, frame.height, std::mem::take(&mut frame.pixels)),
            None => (0, 0, Vec::new()),
        })
    }
}

// ---------------------------------------------------------------------------
// Test interface: org.namtor.Test1 (issue #51)
// ---------------------------------------------------------------------------

/// `org.namtor.Test1`: the recognition test of the settings app.
///
/// The one place a similarity leaves the daemon, and for that reason an
/// interface of its own rather than a method on a manager interface, as with
/// [`PreviewIface`]. It has a method and no signal: the reply goes to the
/// caller alone.
struct TestIface {
    svc: Arc<Svc3>,
}

impl TestIface {
    fn new(svc: Arc<Svc3>) -> Self {
        Self { svc }
    }
}

#[interface(name = "org.namtor.Test1")]
impl TestIface {
    /// Look at the face in front of the camera once and compare it with
    /// `uid`'s profiles. `verdict` is `match`, `no_match`, `no_face` or
    /// `no_profile`; `similarity` and `accept_from` are whole percentages,
    /// the second being what a login accepts from; `liveness` is `passed`,
    /// `failed` or `not_checked`.
    ///
    /// Answered to a caller that has unlocked, about its own uid (root: any
    /// uid); `org.namtor.Error.Challenge` and `.Denied` otherwise.
    /// `org.namtor.Error.CameraBusy` when an enrollment, an authentication
    /// or another program has the camera. Not an authentication: it grants
    /// nothing and does not count towards the failure backoff.
    #[zbus(
        name = "Recognize",
        out_args("verdict", "similarity", "accept_from", "liveness")
    )]
    async fn recognize(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        uid: u32,
    ) -> Result<(String, u32, u32, String), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        // Refusals are answered from here: a caller that is not allowed a
        // test does not get a thread started for one.
        self.svc
            .may_recognize(&peer, uid)
            .map_err(Manager3DBusError::from)?;
        // The test itself takes as long as an authentication, and this
        // connection has one executor thread for every client of the daemon.
        let svc = Arc::clone(&self.svc);
        let outcome = off_executor("namtor-recognize", move || svc.recognize(&peer, uid))
            .await
            .ok_or_else(|| {
                Manager3DBusError::State("the recognition test did not complete".into())
            })?
            .map_err(Manager3DBusError::from)?;
        Ok((
            outcome.verdict.as_wire().to_string(),
            outcome.similarity_percent,
            outcome.accept_from_percent,
            outcome.liveness.as_wire().to_string(),
        ))
    }
}

/// Run `work` on a thread of its own, named `thread`, and wait for it
/// without blocking.
///
/// An interface method runs on the connection's executor, which is one
/// thread: a method that blocks there stops the daemon answering anybody.
/// A recognition test takes as long as an authentication, and an unlock as
/// long as somebody takes to type a password.
///
/// The thread ends when `work` returns; nothing here can end it sooner, so
/// `work` has to be bounded by itself.
///
/// `None` if the thread could not be started or `work` unwound.
async fn off_executor<T: Send + 'static>(
    thread: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let slot: Arc<Handoff<T>> = Arc::new(Handoff::default());
    let finished = Finished(Arc::clone(&slot));
    let spawned = std::thread::Builder::new()
        .name(thread.into())
        .spawn(move || {
            // Moved in first, so that it is dropped, and the waiter woken,
            // on every way out of this closure.
            let finished = finished;
            let value = work();
            finished.0.lock().value = Some(value);
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, thread, "could not start a thread for a D-Bus call");
        return None;
    }
    Waiting(slot).await
}

/// Where the worker thread leaves its result for the waiting task.
struct Handoff<T>(std::sync::Mutex<HandoffState<T>>);

struct HandoffState<T> {
    value: Option<T>,
    /// The worker is done, with or without a value.
    done: bool,
    waker: Option<std::task::Waker>,
}

impl<T> Default for Handoff<T> {
    fn default() -> Self {
        Self(std::sync::Mutex::new(HandoffState {
            value: None,
            done: false,
            waker: None,
        }))
    }
}

impl<T> Handoff<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, HandoffState<T>> {
        // Poisoned only by a panic between two field writes; the fields are
        // still what they were.
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Marks the handoff done when the worker thread lets go of it, whether it
/// returned or unwound, and wakes whoever is waiting.
struct Finished<T>(Arc<Handoff<T>>);

impl<T> Drop for Finished<T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = self.0.lock();
            state.done = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// The waiting side of a [`Handoff`].
struct Waiting<T>(Arc<Handoff<T>>);

impl<T> std::future::Future for Waiting<T> {
    type Output = Option<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut state = self.0.lock();
        if state.done {
            return std::task::Poll::Ready(state.value.take());
        }
        state.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

// ---------------------------------------------------------------------------
// v3 interface: org.namtor.Manager3
// ---------------------------------------------------------------------------

struct Manager3Iface {
    svc: Arc<Svc3>,
    monitor: MonitorRunning,
}

impl Manager3Iface {
    fn new(svc: Arc<Svc3>, monitor: MonitorRunning) -> Self {
        Self { svc, monitor }
    }

    async fn emit_drained_v3(
        emitter: &SignalEmitter<'_>,
        svc: &Svc3,
    ) -> Result<(), Manager3DBusError> {
        for sig in svc.drain_signals() {
            match sig {
                Manager3Signal::EnrollmentProgress(p) => {
                    Manager3IfaceSignals::enrollment_progress(emitter, &p.session, &p)
                        .await
                        .map_err(Manager3DBusError::ZBus)?;
                }
                Manager3Signal::EnrollmentCompleted {
                    session_id,
                    profile_id,
                } => {
                    Manager3IfaceSignals::enrollment_completed(emitter, &session_id, &profile_id)
                        .await
                        .map_err(Manager3DBusError::ZBus)?;
                }
                Manager3Signal::ProfileChanged { uid, id } => {
                    Manager3IfaceSignals::profile_changed(emitter, uid, &id)
                        .await
                        .map_err(Manager3DBusError::ZBus)?;
                }
                Manager3Signal::StatusChanged(status) => {
                    Manager3IfaceSignals::status_changed(emitter, &status)
                        .await
                        .map_err(Manager3DBusError::ZBus)?;
                }
            }
        }
        Ok(())
    }
}

#[interface(name = "org.namtor.Manager3")]
impl Manager3Iface {
    #[zbus(name = "StartEnrollment")]
    async fn start_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        uid: u32,
        name: &str,
    ) -> Result<String, Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        if !self.monitor.get() {
            return Err(Manager3DBusError::State(NOT_MONITORED.into()));
        }
        let session = self
            .svc
            .start_enrollment(&peer, uid, name)
            .map_err(Manager3DBusError::from)?;
        // The monitor may have ended while the session was being set up,
        // and swept before the session was there to be swept.
        if !self.monitor.get() {
            self.svc.shutdown();
            return Err(Manager3DBusError::State(NOT_MONITORED.into()));
        }
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(session)
    }

    #[zbus(name = "CancelEnrollment")]
    async fn cancel_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<(), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        self.svc
            .cancel_enrollment(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "CommitProfile")]
    async fn commit_profile(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<String, Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        let profile = self
            .svc
            .commit_profile(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(profile)
    }

    #[zbus(name = "StopEnrollment")]
    async fn stop_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<(), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        self.svc
            .stop_enrollment(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "ResumeEnrollment")]
    async fn resume_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<(), Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        self.svc
            .resume_enrollment(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(())
    }

    #[zbus(name = "ReviewEnrollment")]
    async fn review_enrollment(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<contract::EnrollmentReviewV3, Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        let review = self
            .svc
            .review_enrollment(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(review)
    }

    #[zbus(name = "PollProgress")]
    async fn poll_progress(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session: &str,
    ) -> Result<contract::PollProgressReply, Manager3DBusError> {
        let peer = resolve_peer_identity(conn, &header).await?;
        let reply = self
            .svc
            .poll_progress(&peer, session)
            .map_err(Manager3DBusError::from)?;
        Self::emit_drained_v3(&emitter, &self.svc).await?;
        Ok(reply)
    }

    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        contract::API_VERSION_V3
    }

    #[zbus(signal)]
    async fn enrollment_progress(
        emitter: &SignalEmitter<'_>,
        session: &str,
        progress: &contract::EnrollmentProgressV3,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn enrollment_completed(
        emitter: &SignalEmitter<'_>,
        session: &str,
        profile: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn profile_changed(emitter: &SignalEmitter<'_>, uid: u32, id: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_changed(emitter: &SignalEmitter<'_>, status: &StatusReport)
        -> zbus::Result<()>;
}

fn emit_drained_blocking(conn: &zbus::blocking::Connection, svc: &Svc) {
    for sig in svc.drain_signals() {
        let res = match sig {
            crate::dbus::ManagerSignal::EnrollmentProgress(p) => conn.emit_signal(
                None::<&str>,
                contract::OBJECT_PATH,
                contract::INTERFACE,
                contract::signal::ENROLLMENT_PROGRESS,
                &(p.session_id.as_str(), &p),
            ),
            crate::dbus::ManagerSignal::EnrollmentCompleted {
                session_id,
                profile_id,
            } => conn.emit_signal(
                None::<&str>,
                contract::OBJECT_PATH,
                contract::INTERFACE,
                contract::signal::ENROLLMENT_COMPLETED,
                &(session_id.as_str(), profile_id.as_str()),
            ),
            crate::dbus::ManagerSignal::ProfileChanged { uid, id } => conn.emit_signal(
                None::<&str>,
                contract::OBJECT_PATH,
                contract::INTERFACE,
                contract::signal::PROFILE_CHANGED,
                &(uid, id.as_str()),
            ),
            crate::dbus::ManagerSignal::StatusChanged(status) => conn.emit_signal(
                None::<&str>,
                contract::OBJECT_PATH,
                contract::INTERFACE,
                contract::signal::STATUS_CHANGED,
                &status,
            ),
        };
        if let Err(e) = res {
            tracing::warn!(error = %e, "disconnect monitor: failed to emit signal");
        }
    }
}

/// Error from starting or running the bus service.
#[derive(Debug, thiserror::Error)]
pub enum BusServiceError {
    #[error("zbus: {0}")]
    ZBus(#[from] zbus::Error),
    #[error("name already taken: {0}")]
    NameTaken(String),
    #[error("thread: {0}")]
    Thread(#[source] std::io::Error),
}

/// Handle to the running D-Bus manager service. [`Self::shutdown`] releases
/// the name and closes the connection.
pub struct ManagerBusService {
    conn: zbus::blocking::Connection,
    /// Whether [`Self::monitor_disconnects`] is running; the interfaces
    /// start no enrollment while it is not.
    monitor: MonitorRunning,
}

/// The connection a `NameOwnerChanged` says has left the bus, if that is
/// what it says.
///
/// A connection that disconnects loses its unique name: the signal carries
/// that name as the name and as its old owner, and no new owner. A
/// well-known name being given up has no new owner either, and its old
/// owner is a connection that is still there. Taking that one for gone
/// ended the session and the unlock of a client that had only released a
/// name of its own.
fn departed_connection<'a>(
    name: &'a str,
    old_owner: Option<&str>,
    new_owner: Option<&str>,
) -> Option<&'a str> {
    (name.starts_with(':') && old_owner == Some(name) && new_owner.is_none()).then_some(name)
}

/// What the disconnect monitor's thread holds for as long as it runs.
///
/// Dropped on every way out of the thread: its loop ending because the bus
/// connection closed, a panic, and the thread never having started. From
/// then on nothing would end the session of a client that leaves, so the
/// sessions end here and no new one starts (issue #57).
struct MonitorGuard {
    running: MonitorRunning,
    svc: Arc<Svc>,
    svc3: Arc<Svc3>,
}

impl MonitorGuard {
    fn start(running: MonitorRunning, svc: Arc<Svc>, svc3: Arc<Svc3>) -> Self {
        running.set(true);
        Self { running, svc, svc3 }
    }
}

impl Drop for MonitorGuard {
    fn drop(&mut self) {
        // The flag first, the sweep second: a session started in between is
        // ended by the method that started it, which looks at the flag again
        // once the session exists.
        self.running.set(false);
        let (ended, stuck) = self.svc3.shutdown();
        self.svc.shutdown();
        if stuck > 0 {
            tracing::error!(
                sessions = ended,
                stuck,
                "disconnect monitor stopped; enrollment workers did not stop, \
                 the IR emitter may remain armed"
            );
        } else if ended > 0 {
            tracing::warn!(
                sessions = ended,
                "disconnect monitor stopped with enrollment sessions open; they were ended"
            );
        } else {
            // The ordinary case: the service was shut down, and whoever did
            // that had ended the sessions already.
            tracing::info!("disconnect monitor stopped");
        }
    }
}

impl ManagerBusService {
    /// Connect to the system bus, serve `/org/namtor/Manager` (v1) and
    /// `/org/namtor/Manager2` (v2) at the same object path, and own
    /// `org.namtor.Manager`. Returns `Err(NameTaken)` if another process
    /// already owns the name — the caller logs and exits cleanly.
    pub fn start_system(
        svc: Arc<Svc>,
        svc2: Arc<Svc2>,
        svc3: Arc<Svc3>,
    ) -> Result<Self, BusServiceError> {
        let monitor = MonitorRunning::default();
        let iface = ManagerIface::new(svc, monitor.clone());
        let iface2 = Manager2Iface::new(svc2);
        let access = AccessIface::new(svc3.clone());
        let preview = PreviewIface::new(svc3.clone());
        let test = TestIface::new(svc3.clone());
        let iface3 = Manager3Iface::new(svc3, monitor.clone());
        let conn = connection::Builder::system()?
            .serve_at(contract::OBJECT_PATH, iface)?
            .serve_at(contract::OBJECT_PATH, iface2)?
            .serve_at(contract::OBJECT_PATH, iface3)?
            .serve_at(contract::OBJECT_PATH, access)?
            .serve_at(contract::OBJECT_PATH, preview)?
            .serve_at(contract::OBJECT_PATH, test)?
            .allow_name_replacements(false)
            .name(contract::BUS_NAME)?
            .build()
            .map_err(|e| match e {
                zbus::Error::NameTaken => BusServiceError::NameTaken(contract::BUS_NAME.into()),
                other => BusServiceError::ZBus(other),
            })?;
        tracing::info!(
            bus = contract::BUS_NAME,
            path = contract::OBJECT_PATH,
            "manager d-bus service registered on system bus (v1 + v2 + v3)"
        );
        Ok(Self { conn, monitor })
    }

    /// Release the well-known name and close the connection.
    ///
    /// Closed, not dropped: the disconnect monitor's thread and any method
    /// still waiting for a thread of its own hold the connection too, and
    /// would keep it open. Closing it is also what ends the monitor's loop,
    /// which takes the open enrollment sessions with it.
    pub fn shutdown(self) {
        if let Err(e) = self.conn.release_name(contract::BUS_NAME) {
            tracing::warn!(error = %e, "failed to release bus name");
        }
        if let Err(e) = self.conn.close() {
            tracing::warn!(error = %e, "failed to close the manager's bus connection");
        }
        tracing::info!("manager d-bus service stopped");
    }

    /// Connect to the session bus (for tests).
    #[cfg(test)]
    fn start_session(
        svc: Arc<Svc>,
        svc2: Arc<Svc2>,
        svc3: Arc<Svc3>,
    ) -> Result<Self, BusServiceError> {
        let monitor = MonitorRunning::default();
        let iface = ManagerIface::new(svc, monitor.clone());
        let iface2 = Manager2Iface::new(svc2);
        let access = AccessIface::new(svc3.clone());
        let preview = PreviewIface::new(svc3.clone());
        let test = TestIface::new(svc3.clone());
        let iface3 = Manager3Iface::new(svc3, monitor.clone());
        let conn = connection::Builder::session()?
            .serve_at(contract::OBJECT_PATH, iface)?
            .serve_at(contract::OBJECT_PATH, iface2)?
            .serve_at(contract::OBJECT_PATH, iface3)?
            .serve_at(contract::OBJECT_PATH, access)?
            .serve_at(contract::OBJECT_PATH, preview)?
            .serve_at(contract::OBJECT_PATH, test)?
            .allow_name_replacements(false)
            .name(contract::BUS_NAME)?
            .build()
            .map_err(|e| match e {
                zbus::Error::NameTaken => BusServiceError::NameTaken(contract::BUS_NAME.into()),
                other => BusServiceError::ZBus(other),
            })?;
        Ok(Self { conn, monitor })
    }

    /// Build a p2p pair for testing: returns (service, client). The service
    /// side serves v1, v2, and v3 interfaces; the client side can call
    /// methods and introspect.
    #[cfg(test)]
    fn start_p2p(
        svc: Arc<Svc>,
        svc2: Arc<Svc2>,
        svc3: Arc<Svc3>,
    ) -> Result<(Self, zbus::blocking::Connection), BusServiceError> {
        let (s0, s1) = zbus::connection::socket::Channel::pair();
        let guid = zbus::Guid::generate();
        let monitor = MonitorRunning::default();
        let iface = ManagerIface::new(svc, monitor.clone());
        let iface2 = Manager2Iface::new(svc2);
        let access = AccessIface::new(svc3.clone());
        let preview = PreviewIface::new(svc3.clone());
        let test = TestIface::new(svc3.clone());
        let iface3 = Manager3Iface::new(svc3, monitor.clone());
        let conn = zbus::blocking::connection::Builder::authenticated_socket(s0, guid.clone())?
            .p2p()
            .serve_at(contract::OBJECT_PATH, iface)?
            .serve_at(contract::OBJECT_PATH, iface2)?
            .serve_at(contract::OBJECT_PATH, iface3)?
            .serve_at(contract::OBJECT_PATH, access)?
            .serve_at(contract::OBJECT_PATH, preview)?
            .serve_at(contract::OBJECT_PATH, test)?
            .build()?;
        let client = zbus::blocking::connection::Builder::authenticated_socket(s1, guid)?
            .p2p()
            .build()?;
        Ok((Self { conn, monitor }, client))
    }

    /// Serve on the bus at `address` (for tests). Unlike a p2p pair, a bus
    /// gives every caller a unique name and credentials to resolve.
    #[cfg(test)]
    fn start_at(
        address: &str,
        svc: Arc<Svc>,
        svc2: Arc<Svc2>,
        svc3: Arc<Svc3>,
    ) -> Result<Self, BusServiceError> {
        let monitor = MonitorRunning::default();
        let iface = ManagerIface::new(svc, monitor.clone());
        let iface2 = Manager2Iface::new(svc2);
        let access = AccessIface::new(svc3.clone());
        let preview = PreviewIface::new(svc3.clone());
        let test = TestIface::new(svc3.clone());
        let iface3 = Manager3Iface::new(svc3, monitor.clone());
        let conn = connection::Builder::address(address)?
            .serve_at(contract::OBJECT_PATH, iface)?
            .serve_at(contract::OBJECT_PATH, iface2)?
            .serve_at(contract::OBJECT_PATH, iface3)?
            .serve_at(contract::OBJECT_PATH, access)?
            .serve_at(contract::OBJECT_PATH, preview)?
            .serve_at(contract::OBJECT_PATH, test)?
            .name(contract::BUS_NAME)?
            .build()?;
        Ok(Self { conn, monitor })
    }

    /// Underlying blocking connection (for test introspection).
    #[cfg(test)]
    #[allow(dead_code)]
    fn connection(&self) -> &zbus::blocking::Connection {
        &self.conn
    }

    /// Spawn a background thread that watches `org.freedesktop.DBus.NameOwnerChanged`
    /// and, when a connection leaves the bus, ends its enrollment sessions,
    /// withdraws its pending unlock and forgets that it had unlocked.
    ///
    /// No enrollment starts unless this has been called and its thread is
    /// running, and a thread that ends takes the open sessions with it
    /// (issue #57). It ends when the connection is closed
    /// ([`Self::shutdown`], or the bus going away); the `JoinHandle` is for
    /// waiting for that.
    pub fn monitor_disconnects(
        &self,
        svc: Arc<Svc>,
        svc3: Arc<Svc3>,
    ) -> Result<std::thread::JoinHandle<()>, BusServiceError> {
        let conn = self.conn.clone();
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).map_err(BusServiceError::ZBus)?;
        let iter = dbus
            .receive_name_owner_changed()
            .map_err(BusServiceError::ZBus)?;
        let emit_conn = conn.clone();
        // Subscribed: from here on a client that leaves is noticed. Made
        // before the thread and moved into it, so that it is dropped, and
        // the flag lowered again, if the thread does not start.
        let guard = MonitorGuard::start(self.monitor.clone(), Arc::clone(&svc), Arc::clone(&svc3));
        std::thread::Builder::new()
            .name("namtor-disconnects".into())
            .spawn(move || {
                let _guard = guard;
                for msg in iter {
                    let Ok(args) = msg.args() else {
                        continue;
                    };
                    let Some(gone) = departed_connection(
                        args.name().as_str(),
                        args.old_owner().as_ref().map(|o| o.as_str()),
                        args.new_owner().as_ref().map(|o| o.as_str()),
                    ) else {
                        continue;
                    };
                    svc.handle_disconnect_by_bus_name(gone);
                    svc3.handle_disconnect_by_bus_name(gone);
                    emit_drained_blocking(&emit_conn, &svc);
                }
            })
            .map_err(BusServiceError::Thread)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::ApiError;
    use crate::manager::contract;
    use crate::manager::store::NullProfileStore;
    use tempfile::TempDir;
    use zbus::blocking::fdo::IntrospectableProxy;

    fn new_svc() -> Arc<Svc> {
        Arc::new(ManagerService::new(SystemPolkit::for_testing()))
    }

    fn new_svc2() -> Arc<Svc2> {
        let tmp = TempDir::new().expect("tempdir");
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        Arc::new(
            Manager2Service::new(
                SystemPolkit::for_testing(),
                store,
                tmp.path().join("pam.d"),
                tmp.path().join("registry"),
            )
            .with_module_root(tmp.path().to_path_buf()),
        )
    }

    fn new_svc3() -> Arc<Svc3> {
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        Arc::new(Manager3Service::new(SystemPolkit::for_testing(), store))
    }

    /// p2p introspection must declare the frozen method/signal/property set.
    #[test]
    fn p2p_introspection_matches_frozen_contract() {
        let svc = new_svc();
        let svc2 = new_svc2();
        let svc3 = new_svc3();
        let (service, client) = ManagerBusService::start_p2p(svc, svc2, svc3).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("introspect proxy");
        let xml = proxy.introspect().expect("introspect");

        let frozen = contract::INTROSPECTION_XML;
        let frozen_squashed = squash_xml(frozen);
        let live_squashed = squash_xml(&xml);

        for method in contract::method::ALL {
            let needle = format!(r#"<method name="{method}">"#);
            assert!(
                live_squashed.contains(&needle),
                "live introspection missing method {method}"
            );
            assert!(
                frozen_squashed.contains(&needle),
                "frozen contract missing method {method}"
            );
        }
        for signal in contract::signal::ALL {
            let needle = format!(r#"<signal name="{signal}">"#);
            assert!(
                live_squashed.contains(&needle),
                "live introspection missing signal {signal}"
            );
        }
        assert!(
            live_squashed.contains(r#"<property name="ApiVersion" type="u" access="read"/>"#),
            "live introspection missing ApiVersion property"
        );
    }

    /// The frozen contract's introspection XML must be servable and
    /// retrievable via the standard Introspectable interface.
    #[test]
    fn p2p_introspection_contains_manager_interface() {
        let svc = new_svc();
        let svc2 = new_svc2();
        let svc3 = new_svc3();
        let (service, client) = ManagerBusService::start_p2p(svc, svc2, svc3).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = proxy.introspect().expect("introspect");
        assert!(
            xml.contains("org.namtor.Manager"),
            "live XML missing interface name"
        );
        assert!(xml.contains("ListProfiles"));
        assert!(xml.contains("StartEnrollment"));
        assert!(xml.contains("CommitProfile"));
        assert!(xml.contains("GetStatus"));
        assert!(xml.contains("EnrollmentProgress"));
        assert!(xml.contains("EnrollmentCompleted"));
        assert!(xml.contains("ProfileChanged"));
        assert!(xml.contains("StatusChanged"));
        assert!(xml.contains("ApiVersion"));
    }

    /// True when a D-Bus session bus is reachable. Headless CI has no
    /// session bus; `start_session()` would block forever waiting for the
    /// connection. Guard tests that need a real bus with this so they skip
    /// cleanly instead of hanging.
    fn session_bus_available() -> bool {
        std::env::var("DBUS_SESSION_BUS_ADDRESS").is_ok()
    }

    /// Duplicate owner: a second service trying to own the same name on the
    /// same bus must get `NameTaken`, not panic or hang.
    #[test]
    fn duplicate_owner_gets_name_taken() {
        if !session_bus_available() {
            eprintln!("skip: no DBUS_SESSION_BUS_ADDRESS (headless)");
            return;
        }
        let svc1 = new_svc();
        let svc1v2 = new_svc2();
        let svc1v3 = new_svc3();
        let first = ManagerBusService::start_session(svc1, svc1v2, svc1v3);
        if first.is_err() {
            return;
        }
        let first = first.expect("first session owner");

        let svc2 = new_svc();
        let svc2v2 = new_svc2();
        let svc2v3 = new_svc3();
        let second = ManagerBusService::start_session(svc2, svc2v2, svc2v3);

        match second {
            Err(BusServiceError::NameTaken(name)) => {
                assert_eq!(name, contract::BUS_NAME);
            }
            Err(e) => {
                panic!("expected NameTaken, got: {e:?}");
            }
            Ok(service2) => {
                let _ = first.conn.release_name(contract::BUS_NAME);
                service2.shutdown();
                panic!("expected NameTaken, got Ok (second owner succeeded)");
            }
        }
        first.shutdown();
    }

    /// SIGTERM-equivalent: shutdown releases the name and drops the
    /// connection without panicking.
    #[test]
    fn shutdown_releases_name_and_drops_cleanly() {
        if !session_bus_available() {
            eprintln!("skip: no DBUS_SESSION_BUS_ADDRESS (headless)");
            return;
        }
        let svc = new_svc();
        let svc2 = new_svc2();
        let svc3 = new_svc3();
        let service = ManagerBusService::start_session(svc, svc2, svc3);
        if service.is_err() {
            return;
        }
        let service = service.expect("session owner");
        service.shutdown();
    }

    /// `ApiVersion` property must be the frozen value.
    #[test]
    fn api_version_property_is_frozen() {
        assert_eq!(contract::API_VERSION, 1);
        let svc = new_svc();
        let iface = ManagerIface::new(svc, MonitorRunning::default());
        assert_eq!(iface.api_version(), contract::API_VERSION);
    }

    /// `ApiError` → `ManagerDBusError` mapping covers all variants.
    #[test]
    fn api_error_maps_to_dbus_error_variants() {
        let denied: ManagerDBusError = ApiError::Denied { action: "x".into() }.into();
        assert!(matches!(denied, ManagerDBusError::Denied(_)));

        let challenge: ManagerDBusError = ApiError::Challenge("y".into()).into();
        assert!(matches!(challenge, ManagerDBusError::Challenge(_)));

        let not_found: ManagerDBusError = ApiError::NotFound("p".into()).into();
        assert!(matches!(not_found, ManagerDBusError::NotFound(_)));

        let exists: ManagerDBusError = ApiError::Exists("p".into()).into();
        assert!(matches!(exists, ManagerDBusError::Exists(_)));

        let snf: ManagerDBusError = ApiError::SessionNotFound("s".into()).into();
        assert!(matches!(snf, ManagerDBusError::SessionNotFound(_)));

        let busy: ManagerDBusError = ApiError::SessionBusy(42).into();
        assert!(matches!(busy, ManagerDBusError::SessionBusy(_)));

        let state: ManagerDBusError = ApiError::State("bad".into()).into();
        assert!(matches!(state, ManagerDBusError::State(_)));
    }

    fn squash_xml(xml: &str) -> String {
        let mut out = String::with_capacity(xml.len());
        let mut ws = false;
        for c in xml.chars() {
            if c.is_whitespace() {
                if !ws {
                    out.push(' ');
                }
                ws = true;
            } else {
                out.push(c);
                ws = false;
            }
        }
        out
    }

    #[test]
    fn p2p_introspection_contains_v2_interface() {
        let svc = new_svc();
        let svc2 = new_svc2();
        let svc3 = new_svc3();
        let (service, client) = ManagerBusService::start_p2p(svc, svc2, svc3).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = proxy.introspect().expect("introspect");
        assert!(xml.contains("org.namtor.Manager2"), "missing v2 interface");
        assert!(xml.contains("ListPamServices"));
        assert!(xml.contains("SetPamServiceEnabled"));
        assert!(xml.contains("GetProtectionStatus"));
        assert!(xml.contains("PamServicesChanged"));
        assert!(xml.contains("ProtectionStatusChanged"));
    }

    #[test]
    fn v2_api_version_property_is_frozen() {
        assert_eq!(contract::API_VERSION_V2, 2);
        let svc2 = new_svc2();
        let iface = Manager2Iface::new(svc2);
        assert_eq!(iface.api_version(), contract::API_VERSION_V2);
    }

    // -----------------------------------------------------------------------
    // v3 interface tests
    // -----------------------------------------------------------------------

    /// p2p introspection must declare the v3 interface.
    #[test]
    fn p2p_introspection_contains_v3_interface() {
        let svc = new_svc();
        let svc2 = new_svc2();
        let svc3 = new_svc3();
        let (service, client) = ManagerBusService::start_p2p(svc, svc2, svc3).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = proxy.introspect().expect("introspect");
        assert!(xml.contains("org.namtor.Manager3"), "missing v3 interface");
        assert!(xml.contains("StartEnrollment"));
        assert!(xml.contains("CancelEnrollment"));
        assert!(xml.contains("CommitProfile"));
        assert!(xml.contains("StopEnrollment"));
        assert!(xml.contains("ResumeEnrollment"));
        assert!(xml.contains("ReviewEnrollment"));
        assert!(xml.contains("PollProgress"));
    }

    /// Issue #43 made uid 0 sufficient on its own. A caller the bus reports
    /// no uid for must therefore be refused; `unwrap_or(0)` made it root.
    #[test]
    fn a_caller_without_a_uid_is_refused_not_taken_for_root() {
        let nobody = zbus::fdo::ConnectionCredentials::default();
        assert!(caller_uid(&nobody).is_err());

        let alice = zbus::fdo::ConnectionCredentials::default().set_unix_user_id(1000);
        assert_eq!(caller_uid(&alice).ok(), Some(1000));
        let root = zbus::fdo::ConnectionCredentials::default().set_unix_user_id(0);
        assert_eq!(caller_uid(&root).ok(), Some(0));
    }

    /// Issue #43: unlocking is its own interface, next to the frozen v1–v3
    /// contracts rather than inside one of them.
    #[test]
    fn p2p_introspection_contains_the_access_interface() {
        let (service, client) =
            ManagerBusService::start_p2p(new_svc(), new_svc2(), new_svc3()).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = proxy.introspect().expect("introspect");
        assert!(
            xml.contains(contract::INTERFACE_ACCESS),
            "missing {}",
            contract::INTERFACE_ACCESS
        );
        assert!(
            xml.contains(r#"<method name="Unlock">"#) || xml.contains(r#"<method name="Unlock"/>"#)
        );
    }

    /// Issue #47: the preview has an interface of its own, beside the frozen
    /// contracts. Its shape is pinned here because the client is written
    /// against it, and so is what it must never have: a signal would hand the
    /// picture to everybody listening on the system bus.
    #[test]
    fn p2p_introspection_contains_the_preview_interface() {
        let (service, client) =
            ManagerBusService::start_p2p(new_svc(), new_svc2(), new_svc3()).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = squash_xml(&proxy.introspect().expect("introspect"));

        let open = format!(r#"<interface name="{}">"#, contract::INTERFACE_PREVIEW);
        let start = xml
            .find(&open)
            .unwrap_or_else(|| panic!("missing {}", contract::INTERFACE_PREVIEW));
        let block = &xml[start..];
        let block = &block[..block.find("</interface>").expect("interface is closed")];

        assert!(
            block.contains(concat!(
                r#"<method name="GetFrame"> "#,
                r#"<arg name="session" type="s" direction="in"/> "#,
                r#"<arg name="width" type="u" direction="out"/> "#,
                r#"<arg name="height" type="u" direction="out"/> "#,
                r#"<arg name="pixels" type="ay" direction="out"/> "#,
                r#"</method>"#
            )),
            "GetFrame(session: s) -> (width: u, height: u, pixels: ay), got: {block}"
        );
        assert_eq!(block.matches("<method ").count(), 1, "one method: {block}");
        assert!(!block.contains("<signal"), "pulled, never pushed: {block}");
        assert!(!block.contains("<property"), "{block}");
    }

    // -----------------------------------------------------------------------
    // The preview, end to end over a real bus (issue #47)
    // -----------------------------------------------------------------------

    /// CI sets this so a runner without `dbus-daemon` fails instead of
    /// skipping (the same switch as the client's bus tests).
    const REQUIRE_BUS_ENV: &str = "NAMTOR_REQUIRE_BUS_TESTS";

    /// A `dbus-daemon` nobody else is connected to, killed on drop.
    ///
    /// Who owns a session is decided by unique bus names, and whose uid a
    /// caller has by `GetConnectionCredentials`. Only a bus daemon hands out
    /// either, so the rule cannot be shown end to end on a p2p pair.
    struct PrivateBus {
        daemon: std::process::Child,
        address: String,
        _dir: TempDir,
    }

    impl PrivateBus {
        /// `None` when `dbus-daemon` is not installed and the run does not
        /// insist on it.
        fn start() -> Option<Self> {
            let dir = TempDir::new().expect("tempdir");
            let socket = dir.path().join("bus");
            let config = dir.path().join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={socket}</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                    socket = socket.display(),
                ),
            )
            .expect("bus config");

            let spawned = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .arg("--nofork")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut daemon = match spawned {
                Ok(child) => child,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if std::env::var_os(REQUIRE_BUS_ENV).is_some() {
                        panic!("{REQUIRE_BUS_ENV} is set but dbus-daemon is not installed");
                    }
                    eprintln!("skip: dbus-daemon is not installed");
                    return None;
                }
                Err(e) => panic!("spawn dbus-daemon: {e}"),
            };

            // Wait for the bus to listen rather than for some amount of time.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::os::unix::net::UnixStream::connect(&socket).is_err() {
                if let Some(status) = daemon.try_wait().expect("poll dbus-daemon") {
                    panic!("dbus-daemon exited ({status})");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "dbus-daemon never listened"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            Some(Self {
                daemon,
                address: format!("unix:path={}", socket.display()),
                _dir: dir,
            })
        }

        fn connection(&self) -> zbus::blocking::Connection {
            connection::Builder::address(self.address.as_str())
                .expect("bus address")
                .build()
                .expect("connect to the private bus")
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// polkit's `AuthorizationResult`, `(bba{ss})`.
    #[derive(serde::Serialize, serde::Deserialize, zbus::zvariant::Type)]
    struct AuthorizationResult {
        is_authorized: bool,
        is_challenge: bool,
        details: std::collections::HashMap<String, String>,
    }

    /// polkit, as far as an unlock needs it: it says yes to everybody. The
    /// exchange itself is pinned in `tests/polkit_wire.rs`.
    struct AgreeableAuthority;

    #[interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl AgreeableAuthority {
        #[zbus(name = "CheckAuthorization")]
        fn check_authorization(
            &self,
            _subject: (
                String,
                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            ),
            _action_id: String,
            _details: std::collections::HashMap<String, String>,
            _flags: u32,
            _cancellation_id: String,
        ) -> AuthorizationResult {
            AuthorizationResult {
                is_authorized: true,
                is_challenge: false,
                details: std::collections::HashMap::new(),
            }
        }
    }

    /// The reference camera's geometry, 640x360 grey, a frame every few
    /// milliseconds for as long as it is asked.
    struct ReferenceSizedCamera {
        started: bool,
    }

    impl namtor_capture::source::CaptureSource for ReferenceSizedCamera {
        fn caps(&self) -> namtor_capture::source::SourceCaps {
            namtor_capture::source::SourceCaps {
                spectrum: namtor_capture::source::Spectrum::Ir,
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 640,
                height: 360,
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
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(Some(namtor_capture::frame::Frame {
                data: vec![120; 640 * 360],
                format: namtor_capture::frame::PixFmt::Grey8,
                width: 640,
                height: 360,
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

    /// Everything between the settings app and the picture, with nothing
    /// faked on the path: the real client, a real bus, the real interface,
    /// the caller resolved by the bus daemon, the real service and a real
    /// capture session. Only polkit and the camera are stand-ins.
    ///
    /// The other preview tests hand the service a peer they made up. This is
    /// the one that shows the bus name the daemon compares is the caller's.
    #[test]
    fn over_a_real_bus_the_preview_reaches_its_owner_and_nobody_else() {
        use namtor_client::types::ManagerError;
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let _polkitd = connection::Builder::address(bus.address.as_str())
            .expect("bus address")
            .serve_at("/org/freedesktop/PolicyKit1/Authority", AgreeableAuthority)
            .expect("serve polkit")
            .name("org.freedesktop.PolicyKit1")
            .expect("polkit name")
            .build()
            .expect("fake polkit on the bus");

        let polkit = SystemPolkit::with_connection(bus.connection());
        let tmp = TempDir::new().expect("tempdir");
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        let svc = Arc::new(ManagerService::new(polkit.clone()));
        let svc2 = Arc::new(Manager2Service::new(
            polkit.clone(),
            Arc::clone(&store),
            tmp.path().join("pam.d"),
            tmp.path().join("registry"),
        ));
        let svc3 = Arc::new(Manager3Service::new_with_capture(
            polkit,
            store,
            Box::new(|| Ok(Box::new(ReferenceSizedCamera { started: false }))),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        ));
        let service =
            ManagerBusService::start_at(&bus.address, Arc::clone(&svc), svc2, Arc::clone(&svc3))
                .expect("serve on the bus");
        // No enrollment starts unless the daemon can tell when its client
        // leaves.
        let _monitor = service
            .monitor_disconnects(svc, svc3)
            .expect("the disconnect monitor");

        let uid = nix::unistd::getuid().as_raw();
        let owner = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        owner.unlock().expect("unlock");
        let session = owner.start_enrollment_v3(uid, "alice").expect("start");

        // The owner asks until the first frame has been measured.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let frame = loop {
            if let Some(frame) = owner.preview_frame(&session).expect("the owner may ask") {
                break frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the owner never got a preview"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            (frame.width, frame.height),
            (320, 180),
            "640x360 arrives at half size"
        );
        assert_eq!(frame.pixels, vec![120; 320 * 180]);

        // Another program of the same user, unlocked like the owner: allowed
        // to manage, and still not the one who started this session.
        let same_user = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        same_user.unlock().expect("unlock");
        let refused = same_user.preview_frame(&session);
        assert!(
            matches!(refused, Err(ManagerError::Denied(_))),
            "another connection must be refused, got {refused:?}"
        );

        // One that has not unlocked is told that this is what is missing.
        // Run as root there is no such caller: root needs no unlock, gets as
        // far as the owner check, and is turned away there.
        let locked = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        let not_unlocked = locked.preview_frame(&session);
        if uid == 0 {
            assert!(
                matches!(not_unlocked, Err(ManagerError::Denied(_))),
                "root on another connection must be refused, got {not_unlocked:?}"
            );
        } else {
            assert!(
                matches!(not_unlocked, Err(ManagerError::Challenge(_))),
                "a caller that has not unlocked must be challenged, got {not_unlocked:?}"
            );
        }

        let unknown = owner.preview_frame(&namtor_client::types::SessionId("sess3-none".into()));
        assert!(
            matches!(unknown, Err(ManagerError::SessionNotFound(_))),
            "got {unknown:?}"
        );

        // Stopped: the session is still the owner's, and has nothing to show.
        owner.stop_enrollment_v3(&session.0).expect("stop");
        assert_eq!(owner.preview_frame(&session), Ok(None));

        owner.cancel_enrollment_v3(&session.0).expect("cancel");
    }

    /// Issue #51: the recognition test has an interface of its own, beside
    /// the frozen contracts. Its shape is pinned here because the client is
    /// written against it, and so is what it must never have: a signal would
    /// tell everybody listening on the system bus how similar a face was,
    /// and a fifth value would be more than the owner agreed to let out.
    #[test]
    fn p2p_introspection_contains_the_test_interface() {
        let (service, client) =
            ManagerBusService::start_p2p(new_svc(), new_svc2(), new_svc3()).expect("p2p build");
        let _service = service;

        let proxy = IntrospectableProxy::builder(&client)
            .destination(contract::BUS_NAME)
            .expect("dest")
            .path(contract::OBJECT_PATH)
            .expect("path")
            .build()
            .expect("proxy");
        let xml = squash_xml(&proxy.introspect().expect("introspect"));

        let open = format!(r#"<interface name="{}">"#, contract::INTERFACE_TEST);
        let start = xml
            .find(&open)
            .unwrap_or_else(|| panic!("missing {}", contract::INTERFACE_TEST));
        let block = &xml[start..];
        let block = &block[..block.find("</interface>").expect("interface is closed")];

        assert!(
            block.contains(concat!(
                r#"<method name="Recognize"> "#,
                r#"<arg name="uid" type="u" direction="in"/> "#,
                r#"<arg name="verdict" type="s" direction="out"/> "#,
                r#"<arg name="similarity" type="u" direction="out"/> "#,
                r#"<arg name="accept_from" type="u" direction="out"/> "#,
                r#"<arg name="liveness" type="s" direction="out"/> "#,
                r#"</method>"#
            )),
            "Recognize(uid: u) -> (verdict: s, similarity: u, accept_from: u, liveness: s), \
             got: {block}"
        );
        assert_eq!(block.matches("<method ").count(), 1, "one method: {block}");
        assert!(
            !block.contains("<signal"),
            "a reply, never a signal: {block}"
        );
        assert!(!block.contains("<property"), "{block}");
    }

    /// The versioned interfaces stay as they were: the test is not a method
    /// on any of them.
    #[test]
    fn the_recognition_test_is_on_none_of_the_frozen_interfaces() {
        for (name, xml) in [
            ("v1", contract::INTROSPECTION_XML),
            ("v2", contract::INTROSPECTION_XML_V2),
            ("v3", contract::INTROSPECTION_XML_V3),
        ] {
            assert!(!xml.contains("Recognize"), "{name} contract");
            assert!(!xml.contains(contract::INTERFACE_TEST), "{name} contract");
        }
    }

    // -----------------------------------------------------------------------
    // Work that must not hold up the connection (issue #51)
    // -----------------------------------------------------------------------

    #[test]
    fn off_executor_hands_back_what_the_work_returned() {
        let got = zbus::block_on(off_executor("test", || 6 * 7));
        assert_eq!(got, Some(42));
    }

    /// Work that unwinds must end the wait, not leave the caller of a D-Bus
    /// method waiting for a reply that will never be written.
    #[test]
    fn off_executor_gives_up_when_the_work_unwinds() {
        let got: Option<u32> =
            zbus::block_on(off_executor("test", || panic!("the work fell over")));
        assert_eq!(got, None);
    }

    /// The wait is a wait: polling it while the work runs yields, and the
    /// result arrives when the work is done.
    #[test]
    fn off_executor_does_not_finish_before_the_work_does() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let mut waiting = Box::pin(off_executor("test", move || {
            gate.recv().expect("released");
            7
        }));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(
            std::future::Future::poll(waiting.as_mut(), &mut cx).is_pending(),
            "nothing to hand back while the work is still running"
        );
        release.send(()).expect("the work is waiting");
        assert_eq!(zbus::block_on(waiting), Some(7));
    }

    // -----------------------------------------------------------------------
    // The recognition test, end to end over a real bus (issue #51)
    // -----------------------------------------------------------------------

    use crate::recognition_test::{
        RecognitionOutcome, RecognitionTestError, RecognitionTester, TestLiveness, TestVerdict,
    };

    /// A tester that reports the same match every time, notes whom it was
    /// asked about, and can be held inside a test for as long as a caller
    /// wants to look at the daemon meanwhile.
    struct StandInTester {
        asked: Arc<std::sync::Mutex<Vec<u32>>>,
        gate: Option<Gate>,
    }

    /// Holds a test open: each one is announced on `entered` and then waits
    /// for a word on `release` before it answers.
    struct Gate {
        entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl RecognitionTester for StandInTester {
        fn test_recognition(
            &self,
            target_uid: u32,
        ) -> Result<RecognitionOutcome, RecognitionTestError> {
            self.asked.lock().unwrap().push(target_uid);
            if let Some(gate) = &self.gate {
                gate.entered
                    .lock()
                    .unwrap()
                    .send(())
                    .expect("somebody waits");
                gate.release
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("released");
            }
            Ok(RecognitionOutcome {
                verdict: TestVerdict::Match,
                similarity_percent: 71,
                accept_from_percent: 36,
                liveness: TestLiveness::Passed,
            })
        }
    }

    /// The manager on `bus`, with polkit saying yes to everybody and
    /// `tester` behind the recognition test. Returns what has to stay alive.
    fn serve_with_tester(
        bus: &PrivateBus,
        tester: StandInTester,
    ) -> (zbus::blocking::Connection, ManagerBusService, TempDir) {
        let polkitd = connection::Builder::address(bus.address.as_str())
            .expect("bus address")
            .serve_at("/org/freedesktop/PolicyKit1/Authority", AgreeableAuthority)
            .expect("serve polkit")
            .name("org.freedesktop.PolicyKit1")
            .expect("polkit name")
            .build()
            .expect("fake polkit on the bus");

        let polkit = SystemPolkit::with_connection(bus.connection());
        let tmp = TempDir::new().expect("tempdir");
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        let svc = Arc::new(ManagerService::new(polkit.clone()));
        let svc2 = Arc::new(Manager2Service::new(
            polkit.clone(),
            Arc::clone(&store),
            tmp.path().join("pam.d"),
            tmp.path().join("registry"),
        ));
        let svc3 =
            Arc::new(Manager3Service::new(polkit, store).with_recognition_tester(Arc::new(tester)));
        let service =
            ManagerBusService::start_at(&bus.address, svc, svc2, svc3).expect("serve on the bus");
        (polkitd, service, tmp)
    }

    /// Everything between the settings app and the verify engine, with only
    /// the engine and polkit stood in for: the real client, a real bus, the
    /// real interface, the caller resolved by the bus daemon, the real
    /// service.
    ///
    /// The service tests hand `recognize` a peer they made up. This is the
    /// one that shows the caller the daemon judges is the one that called.
    #[test]
    fn over_a_real_bus_a_recognition_test_answers_an_unlocked_caller_about_itself() {
        use namtor_client::types::{
            LivenessCheck, ManagerError, RecognitionReport, RecognitionVerdict,
        };
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _serving = serve_with_tester(
            &bus,
            StandInTester {
                asked: Arc::clone(&asked),
                gate: None,
            },
        );
        let uid = nix::unistd::getuid().as_raw();
        let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

        // Not unlocked: told that this is what is missing. Run as root there
        // is no such caller, because root needs no unlock.
        if uid != 0 {
            let locked = client.test_recognition(uid);
            assert!(
                matches!(locked, Err(ManagerError::Challenge(_))),
                "a caller that has not unlocked must be challenged, got {locked:?}"
            );
            assert!(asked.lock().unwrap().is_empty(), "and no test was run");
        }

        client.unlock().expect("unlock");
        let report = client.test_recognition(uid).expect("an unlocked caller");
        assert_eq!(
            report,
            RecognitionReport {
                verdict: RecognitionVerdict::Match,
                similarity_percent: 71,
                accept_from_percent: 36,
                liveness: LivenessCheck::Passed,
            }
        );
        assert_eq!(
            (report.similarity_percent, report.accept_from_percent),
            (71, 36),
            "the two numbers arrive in their own places"
        );
        assert_eq!(*asked.lock().unwrap(), [uid]);

        // Unlocked, and still only for itself.
        if uid != 0 {
            let somebody_else = client.test_recognition(uid + 1);
            assert!(
                matches!(somebody_else, Err(ManagerError::Denied(_))),
                "another user's uid must be refused, got {somebody_else:?}"
            );
            assert_eq!(*asked.lock().unwrap(), [uid], "and no test was run");
        }

        // Another connection of the same user has unlocked nothing.
        if uid != 0 {
            let other = DbusManagerClient::connect_over(bus.connection()).expect("connect");
            let locked = other.test_recognition(uid);
            assert!(
                matches!(locked, Err(ManagerError::Challenge(_))),
                "an unlock is one connection's, got {locked:?}"
            );
        }
    }

    /// A test takes seconds, and the daemon serves every D-Bus client from
    /// one executor thread. If `Recognize` ran on it, nothing else would be
    /// answered meanwhile: the app that asked for the test would freeze the
    /// moment it made any other call.
    #[test]
    fn a_running_recognition_test_does_not_hold_up_other_calls() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let _serving = serve_with_tester(
            &bus,
            StandInTester {
                asked: Arc::default(),
                gate: Some(Gate {
                    entered: std::sync::Mutex::new(entered_tx),
                    release: std::sync::Mutex::new(release_rx),
                }),
            },
        );
        let uid = nix::unistd::getuid().as_raw();
        let client = Arc::new(DbusManagerClient::connect_over(bus.connection()).expect("connect"));
        client.unlock().expect("unlock");
        // Connected before the test starts: connecting is itself a call to
        // the daemon.
        let other = DbusManagerClient::connect_over(bus.connection()).expect("connect");

        let testing = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.test_recognition(uid))
        };
        entered
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the test started");

        // The test is now in progress and will stay so until released. The
        // same connection, and another one, are answered meanwhile.
        let (answered_tx, answered) = std::sync::mpsc::channel();
        let asking = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let same = client.list_pam_services().is_ok();
                let another = other.list_pam_services().is_ok();
                let _ = answered_tx.send(same && another);
            })
        };
        let answered = answered.recv_timeout(std::time::Duration::from_secs(5));

        release.send(()).expect("the test is waiting");
        let report = testing.join().expect("the testing thread");
        asking.join().expect("the asking thread");

        assert_eq!(
            answered,
            Ok(true),
            "other calls must be answered while a test is running"
        );
        assert!(report.is_ok(), "and the test still completes: {report:?}");
    }

    // -----------------------------------------------------------------------
    // Unlocking, and clients that leave, over a real bus (issues #56, #57)
    // -----------------------------------------------------------------------

    /// polkit with a password dialog that stays up: every
    /// `CheckAuthorization` waits until the test answers it or the daemon
    /// cancels it.
    struct HeldAuthority {
        asked: std::sync::Mutex<std::sync::mpsc::Sender<String>>,
        dialogs: OpenDialogs,
        cancelled: Arc<std::sync::Mutex<Vec<String>>>,
        /// Leaves a dialog up when the daemon cancels it, as an authority
        /// would whose answer was already on its way.
        ignores_cancellation: bool,
    }

    /// The dialogs that are up, by cancellation id. Dropping an entry takes
    /// the dialog down unanswered.
    type OpenDialogs =
        Arc<std::sync::Mutex<std::collections::HashMap<String, std::sync::mpsc::Sender<bool>>>>;

    /// The test's side of a [`HeldAuthority`]: the person in front of the
    /// dialogs.
    struct Dialogs {
        asked: std::sync::mpsc::Receiver<String>,
        dialogs: OpenDialogs,
        cancelled: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl HeldAuthority {
        fn new() -> (Self, Dialogs) {
            Self::build(false)
        }

        fn ignoring_cancellation() -> (Self, Dialogs) {
            Self::build(true)
        }

        fn build(ignores_cancellation: bool) -> (Self, Dialogs) {
            let (asked_tx, asked) = std::sync::mpsc::channel();
            let dialogs = OpenDialogs::default();
            let cancelled = Arc::default();
            (
                Self {
                    asked: std::sync::Mutex::new(asked_tx),
                    dialogs: Arc::clone(&dialogs),
                    cancelled: Arc::clone(&cancelled),
                    ignores_cancellation,
                },
                Dialogs {
                    asked,
                    dialogs,
                    cancelled,
                },
            )
        }
    }

    impl Dialogs {
        /// Wait for the next dialog to come up; its cancellation id.
        fn next(&self) -> String {
            self.asked
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("polkit was asked")
        }

        /// Whether another dialog comes up within `within`.
        fn another_within(&self, within: std::time::Duration) -> bool {
            self.asked.recv_timeout(within).is_ok()
        }

        /// Type the password into dialog `id`, or refuse.
        fn answer(&self, id: &str, yes: bool) {
            if let Some(dialog) = self.dialogs.lock().unwrap().remove(id) {
                let _ = dialog.send(yes);
            }
        }

        /// Answer every dialog that is up.
        fn answer_all(&self, yes: bool) {
            for (_, dialog) in self.dialogs.lock().unwrap().drain() {
                let _ = dialog.send(yes);
            }
        }

        /// The cancellation ids the daemon has withdrawn.
        fn cancelled(&self) -> Vec<String> {
            self.cancelled.lock().unwrap().clone()
        }
    }

    #[interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl HeldAuthority {
        #[zbus(name = "CheckAuthorization")]
        async fn check_authorization(
            &self,
            _subject: (
                String,
                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            ),
            _action_id: String,
            _details: std::collections::HashMap<String, String>,
            _flags: u32,
            cancellation_id: String,
        ) -> zbus::fdo::Result<AuthorizationResult> {
            let (answer, held) = std::sync::mpsc::channel::<bool>();
            self.dialogs
                .lock()
                .unwrap()
                .insert(cancellation_id.clone(), answer);
            let _ = self.asked.lock().unwrap().send(cancellation_id);
            // Waited for on a thread of its own: this connection has to go
            // on reading, or it would never see the cancellation.
            let verdict = off_executor("held-dialog", move || {
                held.recv_timeout(std::time::Duration::from_secs(30)).ok()
            })
            .await
            .flatten();
            match verdict {
                Some(is_authorized) => Ok(AuthorizationResult {
                    is_authorized,
                    is_challenge: false,
                    details: std::collections::HashMap::new(),
                }),
                None => Err(zbus::fdo::Error::Failed("cancelled".into())),
            }
        }

        #[zbus(name = "CancelCheckAuthorization")]
        fn cancel_check_authorization(&self, cancellation_id: String) {
            if !self.ignores_cancellation {
                self.dialogs.lock().unwrap().remove(&cancellation_id);
            }
            self.cancelled.lock().unwrap().push(cancellation_id);
        }
    }

    /// A camera that never runs out, and says how often it was opened and
    /// whether it is streaming.
    #[derive(Clone, Default)]
    struct WatchedCamera {
        opened: Arc<std::sync::atomic::AtomicUsize>,
        streaming: Arc<std::sync::atomic::AtomicBool>,
    }

    impl WatchedCamera {
        fn opened(&self) -> usize {
            self.opened.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn is_streaming(&self) -> bool {
            self.streaming.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl namtor_capture::source::CaptureSource for WatchedCamera {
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
            if !self.is_streaming() {
                return Err(namtor_capture::source::CaptureError::NotStarted);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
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

    /// The manager on a private bus, with a stand-in for polkit and one for
    /// the camera.
    struct Served {
        service: ManagerBusService,
        svc: Arc<Svc>,
        svc3: Arc<Svc3>,
        /// The daemon's memory of who has unlocked.
        polkit: SystemPolkit,
        camera: WatchedCamera,
        polkitd: zbus::blocking::Connection,
        _tmp: TempDir,
    }

    fn serve_behind<A: zbus::object_server::Interface>(bus: &PrivateBus, authority: A) -> Served {
        let polkitd = connection::Builder::address(bus.address.as_str())
            .expect("bus address")
            .serve_at("/org/freedesktop/PolicyKit1/Authority", authority)
            .expect("serve polkit")
            .name("org.freedesktop.PolicyKit1")
            .expect("polkit name")
            .build()
            .expect("fake polkit on the bus");

        let polkit = SystemPolkit::with_connection(bus.connection());
        let tmp = TempDir::new().expect("tempdir");
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        let svc = Arc::new(ManagerService::new(polkit.clone()));
        let svc2 = Arc::new(Manager2Service::new(
            polkit.clone(),
            Arc::clone(&store),
            tmp.path().join("pam.d"),
            tmp.path().join("registry"),
        ));
        let camera = WatchedCamera::default();
        let for_sessions = camera.clone();
        let svc3 = Arc::new(Manager3Service::new_with_capture(
            polkit.clone(),
            store,
            Box::new(move || {
                for_sessions
                    .opened
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Box::new(for_sessions.clone()))
            }),
            Box::new(|| {
                Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                    as Box<dyn crate::manager::session::EmbedSource>)
            }),
        ));
        let service =
            ManagerBusService::start_at(&bus.address, Arc::clone(&svc), svc2, Arc::clone(&svc3))
                .expect("serve on the bus");
        Served {
            service,
            svc,
            svc3,
            polkit,
            camera,
            polkitd,
            _tmp: tmp,
        }
    }

    impl Served {
        fn monitor(&self) -> std::thread::JoinHandle<()> {
            self.service
                .monitor_disconnects(Arc::clone(&self.svc), Arc::clone(&self.svc3))
                .expect("the disconnect monitor")
        }

        /// Whether the daemon holds `bus_name` to be unlocked.
        fn has_unlocked(&self, bus_name: &str) -> bool {
            use crate::dbus::{action, AuthzDecision, PolkitAuthority};
            let caller = PeerIdentity::for_testing(1000, bus_name.to_string());
            self.polkit.check(action::MANAGE, &caller, 1000) == AuthzDecision::Allowed
        }
    }

    /// Poll `condition` until it holds or `within` has passed.
    fn eventually(within: std::time::Duration, condition: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + within;
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        condition()
    }

    fn unique_name(conn: &zbus::blocking::Connection) -> String {
        conn.unique_name().expect("a bus connection").to_string()
    }

    /// root needs no unlock, so a test about unlocking has nothing to show
    /// when it is run as root.
    fn run_as_root() -> bool {
        if nix::unistd::getuid().is_root() {
            eprintln!("skip: root needs no unlock");
            return true;
        }
        false
    }

    /// Issue #57: without the monitor nothing ends an enrollment whose
    /// client has gone. `app.rs` used to log a warning and carry on.
    #[test]
    fn without_the_disconnect_monitor_no_enrollment_starts() {
        use namtor_client::types::ManagerError;
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let served = serve_behind(&bus, AgreeableAuthority);
        let uid = nix::unistd::getuid().as_raw();
        let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        client.unlock().expect("unlock");

        let v3 = client.start_enrollment_v3(uid, "alice");
        assert!(
            matches!(v3, Err(ManagerError::State(_))),
            "v3 StartEnrollment with nobody watching for disconnects: {v3:?}"
        );
        let v1 = client.start_enrollment(uid, "alice");
        assert!(
            matches!(v1, Err(ManagerError::State(_))),
            "v1 StartEnrollment with nobody watching for disconnects: {v1:?}"
        );
        assert_eq!(served.camera.opened(), 0, "the camera was not touched");
        assert_eq!(served.svc3.cancel_all_sessions(), (0, 0), "no session");

        // With the monitor running both are ordinary calls.
        let _monitor = served.monitor();
        let session = client
            .start_enrollment_v3(uid, "alice")
            .expect("v3 with the monitor running");
        client.cancel_enrollment_v3(&session.0).expect("cancel");
        let session = client
            .start_enrollment(uid, "alice")
            .expect("v1 with the monitor running");
        client.cancel_enrollment(&session).expect("cancel");
    }

    /// Issue #57: the monitor's loop ends when the bus connection drops.
    /// Nothing would then end the sessions that are open, so it does.
    #[test]
    fn a_monitor_that_ends_takes_the_sessions_with_it() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let served = serve_behind(&bus, AgreeableAuthority);
        let monitor = served.monitor();
        let uid = nix::unistd::getuid().as_raw();
        let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        client.unlock().expect("unlock");
        let session = client.start_enrollment_v3(uid, "alice").expect("start");
        client.start_enrollment(uid, "alice").expect("start v1");
        assert!(
            eventually(std::time::Duration::from_secs(5), || served
                .camera
                .is_streaming()),
            "the session captures"
        );

        // The bus goes away under the daemon.
        drop(bus);

        // The thread has ended once it has ended the sessions, and a session
        // has ended once its worker has let go of the camera.
        assert!(
            eventually(std::time::Duration::from_secs(10), || monitor.is_finished()),
            "the monitor thread did not end with its connection"
        );
        assert_eq!(
            served.svc3.session_uid(&session.0),
            None,
            "the session outlived the monitor"
        );
        assert!(!served.camera.is_streaming(), "and the camera is off");
        // The v1 session went the same way: its user can start another.
        let root = PeerIdentity::for_testing(0, ":1.0".into());
        served
            .svc
            .start_enrollment(&root, uid, "alice")
            .expect("no v1 session is left for the user");
    }

    /// Which `NameOwnerChanged` signals say that a connection has gone.
    #[test]
    fn only_a_unique_name_losing_its_owner_is_a_connection_leaving() {
        // A connection disconnects: its unique name loses its owner, itself.
        assert_eq!(
            departed_connection(":1.42", Some(":1.42"), None),
            Some(":1.42")
        );
        // A connection gives up a well-known name and stays.
        assert_eq!(
            departed_connection("org.example.Settings", Some(":1.42"), None),
            None
        );
        // A well-known name passes from one connection to another.
        assert_eq!(
            departed_connection("org.example.Settings", Some(":1.42"), Some(":1.43")),
            None
        );
        // A connection arrives, or takes a name.
        assert_eq!(departed_connection(":1.42", None, Some(":1.42")), None);
        assert_eq!(
            departed_connection("org.example.Settings", None, Some(":1.42")),
            None
        );
        // Nothing the bus sends, and nothing to act on either.
        assert_eq!(departed_connection(":1.42", Some(":1.43"), None), None);
        assert_eq!(departed_connection("", Some(""), None), None);
    }

    /// Stopping the service is one of the ways the monitor ends: the
    /// connection is closed, not merely let go of, and what clients left
    /// running is ended with it.
    #[test]
    fn shutting_the_service_down_ends_the_monitor_and_the_sessions() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let served = serve_behind(&bus, AgreeableAuthority);
        let monitor = served.monitor();
        let uid = nix::unistd::getuid().as_raw();
        let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        client.unlock().expect("unlock");
        let session = client.start_enrollment_v3(uid, "alice").expect("start");
        assert!(
            eventually(std::time::Duration::from_secs(5), || served
                .camera
                .is_streaming()),
            "the session captures"
        );
        let Served {
            service,
            svc3,
            camera,
            polkitd: _polkitd,
            _tmp,
            ..
        } = served;

        service.shutdown();

        assert!(
            eventually(std::time::Duration::from_secs(10), || monitor.is_finished()),
            "the monitor thread outlived the service"
        );
        assert_eq!(svc3.session_uid(&session.0), None, "the session is ended");
        assert!(!camera.is_streaming(), "and the camera is off");
    }

    /// A `NameOwnerChanged` with no new owner is also what a connection
    /// giving up a well-known name looks like. The connection is still
    /// there, and so are its session and its unlock.
    #[test]
    fn a_client_that_gives_up_a_name_of_its_own_has_not_left() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        if run_as_root() {
            return;
        }
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let served = serve_behind(&bus, AgreeableAuthority);
        let _monitor = served.monitor();
        let uid = nix::unistd::getuid().as_raw();

        let conn = bus.connection();
        conn.request_name("org.example.SettingsWindow")
            .expect("a name of the client's own");
        let client = DbusManagerClient::connect_over(conn.clone()).expect("connect");
        client.unlock().expect("unlock");
        let session = client.start_enrollment_v3(uid, "alice").expect("start");

        conn.release_name("org.example.SettingsWindow")
            .expect("release");
        // The monitor reads the bus in order. Once it has seen a second
        // client come and go, it has seen the release too.
        let passer_by = bus.connection();
        let passer_by_name = unique_name(&passer_by);
        DbusManagerClient::connect_over(passer_by.clone())
            .expect("connect")
            .unlock()
            .expect("unlock");
        assert!(served.has_unlocked(&passer_by_name));
        passer_by.close().expect("leave the bus");
        assert!(
            eventually(std::time::Duration::from_secs(5), || !served
                .has_unlocked(&passer_by_name)),
            "a client that left is forgotten"
        );

        assert_eq!(
            served.svc3.session_uid(&session.0),
            Some(uid),
            "the session of a client that is still there was ended"
        );
        assert!(
            served.has_unlocked(&unique_name(&conn)),
            "and its unlock was forgotten"
        );
        // And when it does leave, both go.
        conn.close().expect("leave the bus");
        assert!(
            eventually(std::time::Duration::from_secs(10), || served
                .svc3
                .session_uid(&session.0)
                .is_none()),
            "the session of a client that left is ended"
        );
    }

    /// Issue #56: the daemon serves every D-Bus client from one executor
    /// thread. `Unlock` used to wait for the password dialog on it, so for
    /// as long as anybody left a dialog unanswered nobody was served.
    #[test]
    fn an_unanswered_unlock_does_not_hold_up_other_calls() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        if run_as_root() {
            return;
        }
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (authority, dialogs) = HeldAuthority::new();
        let _served = serve_behind(&bus, authority);
        let client = Arc::new(DbusManagerClient::connect_over(bus.connection()).expect("connect"));
        // Connected before the dialog comes up: connecting is itself a call
        // to the daemon.
        let other = DbusManagerClient::connect_over(bus.connection()).expect("connect");

        let unlocking = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.unlock())
        };
        let dialog = dialogs.next();

        // The dialog is up and stays up. The same connection, and another
        // one, are answered meanwhile.
        let (answered_tx, answered) = std::sync::mpsc::channel();
        let asking = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let same = client.list_pam_services().is_ok();
                let another = other.list_profiles().is_ok();
                let _ = answered_tx.send(same && another);
            })
        };
        let answered = answered.recv_timeout(std::time::Duration::from_secs(5));

        dialogs.answer(&dialog, true);
        let unlocked = unlocking.join().expect("the unlocking thread");
        asking.join().expect("the asking thread");

        assert_eq!(
            answered,
            Ok(true),
            "other calls must be answered while a password dialog is up"
        );
        assert!(
            unlocked.is_ok(),
            "and the unlock still completes: {unlocked:?}"
        );
    }

    /// polkit that gives every question the same answer.
    struct FixedAuthority {
        is_authorized: bool,
        is_challenge: bool,
    }

    #[interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl FixedAuthority {
        #[zbus(name = "CheckAuthorization")]
        fn check_authorization(
            &self,
            _subject: (
                String,
                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            ),
            _action_id: String,
            _details: std::collections::HashMap<String, String>,
            _flags: u32,
            _cancellation_id: String,
        ) -> AuthorizationResult {
            AuthorizationResult {
                is_authorized: self.is_authorized,
                is_challenge: self.is_challenge,
                details: std::collections::HashMap::new(),
            }
        }
    }

    /// Issue #58, end to end: what came of asking decides which of two
    /// different things the app is told. Both used to arrive as `Denied`,
    /// and the app asked for a password in a dialog that had never come up.
    #[test]
    fn over_a_real_bus_nobody_to_ask_is_not_a_refusal() {
        use crate::dbus::NobodyToAsk;
        use namtor_client::types::ManagerError;
        use namtor_client::DbusManagerClient;

        if run_as_root() {
            return;
        }

        // The user was asked and said no.
        {
            let Some(bus) = PrivateBus::start() else {
                return;
            };
            let _served = serve_behind(
                &bus,
                FixedAuthority {
                    is_authorized: false,
                    is_challenge: false,
                },
            );
            let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
            let refused = client.unlock();
            assert!(
                matches!(refused, Err(ManagerError::Denied(_))),
                "a refusal: {refused:?}"
            );
        }

        // The session has no agent: polkit hands the challenge back.
        {
            let Some(bus) = PrivateBus::start() else {
                return;
            };
            let _served = serve_behind(
                &bus,
                FixedAuthority {
                    is_authorized: false,
                    is_challenge: true,
                },
            );
            let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
            assert_eq!(
                client.unlock(),
                Err(ManagerError::UnlockUnavailable(
                    NobodyToAsk::NoAgent.detail().into()
                ))
            );
        }

        // polkit is not there.
        {
            let Some(bus) = PrivateBus::start() else {
                return;
            };
            let served = serve_behind(&bus, AgreeableAuthority);
            served
                .polkitd
                .clone()
                .close()
                .expect("polkit leaves the bus");
            let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
            assert_eq!(
                client.unlock(),
                Err(ManagerError::UnlockUnavailable(
                    NobodyToAsk::NoPolkit.detail().into()
                ))
            );
            // Nothing is left waiting: the caller may ask again.
            assert_eq!(
                client.unlock(),
                Err(ManagerError::UnlockUnavailable(
                    NobodyToAsk::NoPolkit.detail().into()
                ))
            );
        }
    }

    /// A scan the daemon stopped because nobody was watching says so to the
    /// client that asks next, and the client can take it up again.
    #[test]
    fn over_a_real_bus_a_scan_that_was_stopped_unwatched_says_so_and_resumes() {
        use namtor_client::{DbusManagerClient, ManagerClient};

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let _polkitd = connection::Builder::address(bus.address.as_str())
            .expect("bus address")
            .serve_at("/org/freedesktop/PolicyKit1/Authority", AgreeableAuthority)
            .expect("serve polkit")
            .name("org.freedesktop.PolicyKit1")
            .expect("polkit name")
            .build()
            .expect("fake polkit on the bus");
        let polkit = SystemPolkit::with_connection(bus.connection());
        let tmp = TempDir::new().expect("tempdir");
        let store: Arc<dyn crate::manager::store::ProfileStore> = Arc::new(NullProfileStore);
        let svc = Arc::new(ManagerService::new(polkit.clone()));
        let svc2 = Arc::new(Manager2Service::new(
            polkit.clone(),
            Arc::clone(&store),
            tmp.path().join("pam.d"),
            tmp.path().join("registry"),
        ));
        let camera = WatchedCamera::default();
        let for_sessions = camera.clone();
        let svc3 = Arc::new(
            Manager3Service::new_with_capture(
                polkit,
                store,
                Box::new(move || Ok(Box::new(for_sessions.clone()))),
                Box::new(|| {
                    Ok(Box::new(crate::manager::session::MockEmbedSource::new(8))
                        as Box<dyn crate::manager::session::EmbedSource>)
                }),
            )
            .with_unwatched_limit(std::time::Duration::from_millis(300)),
        );
        let service =
            ManagerBusService::start_at(&bus.address, Arc::clone(&svc), svc2, Arc::clone(&svc3))
                .expect("serve on the bus");
        let _monitor = service
            .monitor_disconnects(svc, svc3)
            .expect("the disconnect monitor");

        let uid = nix::unistd::getuid().as_raw();
        let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");
        client.unlock().expect("unlock");
        let session = client.start_enrollment_v3(uid, "alice").expect("start");
        assert!(
            eventually(std::time::Duration::from_secs(5), || camera.is_streaming()),
            "the session captures"
        );

        // The client goes quiet, as an app that hangs does.
        assert!(
            eventually(std::time::Duration::from_secs(5), || !camera.is_streaming()),
            "the camera stayed on with nobody watching"
        );

        // The camera is off a moment before the worker says so.
        assert!(
            eventually(std::time::Duration::from_secs(2), || {
                client
                    .poll_progress_v3(&session.0)
                    .expect("still a session")
                    .is_some_and(|progress| progress.phase == "stopped")
            }),
            "a scan that was stopped never said so"
        );
        assert_eq!(client.preview_frame(&session), Ok(None));

        client.resume_enrollment_v3(&session.0).expect("resume");
        assert!(camera.is_streaming(), "capturing again");
        let progress = client.poll_progress_v3(&session.0).expect("poll");
        assert!(
            progress.is_none_or(|p| p.phase == "capturing"),
            "and saying so"
        );
        client.cancel_enrollment_v3(&session.0).expect("cancel");
    }

    /// One dialog per caller. A second request while the first is waiting
    /// is refused at once, and not as if the user had said no.
    #[test]
    fn a_second_unlock_while_one_is_waiting_is_refused_at_once() {
        use namtor_client::types::ManagerError;
        use namtor_client::DbusManagerClient;

        if run_as_root() {
            return;
        }
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (authority, dialogs) = HeldAuthority::new();
        let _served = serve_behind(&bus, authority);
        let client = Arc::new(DbusManagerClient::connect_over(bus.connection()).expect("connect"));

        let first = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.unlock())
        };
        dialogs.next();

        let (second_tx, second) = std::sync::mpsc::channel();
        let asking_again = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let _ = second_tx.send(client.unlock());
            })
        };
        let second = second.recv_timeout(std::time::Duration::from_secs(3));
        let raised_another = dialogs.another_within(std::time::Duration::from_millis(200));

        dialogs.answer_all(true);
        let first = first.join().expect("the first unlock");
        asking_again.join().expect("the second unlock");
        dialogs.answer_all(true);

        assert!(
            matches!(second, Ok(Err(ManagerError::State(_)))),
            "a second request must be refused at once and not as a refusal by the user, \
             got {second:?}"
        );
        assert!(!raised_another, "and must not put up a second dialog");
        assert!(first.is_ok(), "the first is undisturbed: {first:?}");
    }

    /// A handful of dialogs at most, whoever asks: each one is a thread in
    /// the daemon and a question to polkit.
    #[test]
    fn only_a_few_unlocks_wait_at_once() {
        use namtor_client::types::ManagerError;
        use namtor_client::DbusManagerClient;

        if run_as_root() {
            return;
        }
        const WAITING: usize = crate::manager::dbus::MAX_PENDING_UNLOCKS;

        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (authority, dialogs) = HeldAuthority::new();
        let _served = serve_behind(&bus, authority);

        // Connected before the first dialog comes up: connecting is itself
        // a call to the daemon.
        let mut clients: Vec<DbusManagerClient> = (0..=WAITING)
            .map(|_| DbusManagerClient::connect_over(bus.connection()).expect("connect"))
            .collect();
        let one_more = clients.pop().expect("one more than may wait");

        let mut waiting = Vec::new();
        for client in clients {
            waiting.push(std::thread::spawn(move || client.unlock()));
            dialogs.next();
        }

        let (refused_tx, refused) = std::sync::mpsc::channel();
        let asking = std::thread::spawn(move || {
            let _ = refused_tx.send(one_more.unlock());
        });
        let refused = refused.recv_timeout(std::time::Duration::from_secs(3));
        let raised_another = dialogs.another_within(std::time::Duration::from_millis(200));

        dialogs.answer_all(true);
        for unlocking in waiting {
            let unlocked = unlocking.join().expect("an unlocking thread");
            assert!(
                unlocked.is_ok(),
                "those that waited are served: {unlocked:?}"
            );
        }
        asking.join().expect("the asking thread");
        dialogs.answer_all(true);

        assert!(
            matches!(refused, Ok(Err(ManagerError::State(_)))),
            "one more than the cap must be refused at once, got {refused:?}"
        );
        assert!(!raised_another, "and must not put up a dialog");
    }

    /// A caller that leaves while its dialog is up takes the dialog with it,
    /// and a yes that arrives afterwards unlocks nobody.
    #[test]
    fn an_unlock_whose_caller_has_left_is_cancelled_and_not_remembered() {
        use namtor_client::DbusManagerClient;

        if run_as_root() {
            return;
        }
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (authority, dialogs) = HeldAuthority::new();
        let served = serve_behind(&bus, authority);
        let _monitor = served.monitor();

        let conn = bus.connection();
        let caller = unique_name(&conn);
        let client = DbusManagerClient::connect_over(conn.clone()).expect("connect");
        let unlocking = std::thread::spawn(move || client.unlock());
        let dialog = dialogs.next();

        conn.close().expect("leave the bus");

        assert!(
            eventually(std::time::Duration::from_secs(5), || dialogs
                .cancelled()
                .contains(&dialog)),
            "the dialog of a caller that left stayed up; cancelled: {:?}",
            dialogs.cancelled()
        );
        let _ = unlocking.join();
        assert!(
            !served.has_unlocked(&caller),
            "a name that has left the bus was remembered"
        );
    }

    /// The other order: polkit says yes just as the caller leaves. The
    /// daemon must not remember a name that is gone.
    #[test]
    fn a_yes_for_a_caller_that_has_left_unlocks_nobody() {
        use namtor_client::DbusManagerClient;

        if run_as_root() {
            return;
        }
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        let (authority, dialogs) = HeldAuthority::ignoring_cancellation();
        let served = serve_behind(&bus, authority);
        let _monitor = served.monitor();

        let conn = bus.connection();
        let caller = unique_name(&conn);
        let client = DbusManagerClient::connect_over(conn.clone()).expect("connect");
        let unlocking = std::thread::spawn(move || client.unlock());
        let dialog = dialogs.next();

        conn.close().expect("leave the bus");
        // The daemon has seen the caller leave once it has withdrawn the
        // question. Whether it did is the other test's business; this one
        // only waits for it.
        eventually(std::time::Duration::from_secs(2), || {
            dialogs.cancelled().contains(&dialog)
        });
        // The answer was already on its way: yes.
        dialogs.answer(&dialog, true);
        let _ = unlocking.join();
        // Nothing announces that the daemon is done with a yes it must not
        // act on; give it time to have acted on it.
        std::thread::sleep(std::time::Duration::from_millis(300));

        assert!(
            !served.has_unlocked(&caller),
            "a name that has left the bus was remembered"
        );
    }

    /// v3 ApiVersion property must be frozen at 3.
    #[test]
    fn v3_api_version_property_is_frozen() {
        assert_eq!(contract::API_VERSION_V3, 3);
        let svc3 = new_svc3();
        let iface = Manager3Iface::new(svc3, MonitorRunning::default());
        assert_eq!(iface.api_version(), contract::API_VERSION_V3);
    }
}
