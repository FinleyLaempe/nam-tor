// SPDX-License-Identifier: GPL-3.0-only
//! Live [`ManagerClient`] backed by the **system** D-Bus
//! `org.namtor.Manager` (v1), `org.namtor.Manager2` (v2), and
//! `org.namtor.Manager3` (v3) interfaces (spec §9.1), with
//! `org.namtor.Access1`, `org.namtor.Preview1` and `org.namtor.Test1` beside
//! them.
//!
//! Uses zbus 5's blocking API so the GNOME main loop can call methods
//! synchronously from signal handlers. The presenter's async dispatch
//! wraps these calls on the glib thread pool so the UI never freezes.
//!
//! The `EnrollmentProgress` signal is cached: a background listener thread
//! subscribes to the signal on connect and populates a shared cache; each
//! call to [`DbusManagerClient::poll_progress`] drains the most recent
//! cached signal for the session, falling back to `Ok(None)` when no signal
//! has arrived.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use zbus::blocking::Connection;

use crate::client::ManagerClient;
use crate::pam_edit::{PamEditor, Pkexec};
use crate::types::{
    EnrollmentProgress, EnrollmentProgressV3, EnrollmentReviewV3, ManagerError, ManagerResult,
    PamServiceInfo, PreviewFrame, ProfileId, ProfileInfo, ProtectionStatus, RecognitionReport,
    ReviewOutcome, SessionId, StatusReport,
};

/// v1 interface name.
const INTERFACE_V1: &str = "org.namtor.Manager";
/// v2 interface name.
const INTERFACE_V2: &str = "org.namtor.Manager2";
/// v3 interface name.
const INTERFACE_V3: &str = "org.namtor.Manager3";
/// Unlocking, beside the versioned manager interfaces.
const INTERFACE_ACCESS: &str = "org.namtor.Access1";
/// The enrollment preview, likewise beside them.
const INTERFACE_PREVIEW: &str = "org.namtor.Preview1";
/// The recognition test, likewise.
const INTERFACE_TEST: &str = "org.namtor.Test1";
/// Well-known bus name (same for v1, v2, and v3).
/// The v3 handshake rule, kept beside the client that applies it and
/// mirroring `namtor_daemon::manager::contract::negotiate_version_v3`: the v3
/// interface is a new surface, not backward-compatible with v1 or v2, so a
/// client gets v3 only on an exact match and otherwise fails safely rather
/// than silently speaking a contract it did not ask for.
fn decide_v3_version(daemon: u32, requested: u32) -> ManagerResult<u32> {
    if daemon == requested {
        Ok(daemon)
    } else {
        Err(ManagerError::IncompatibleVersion(format!(
            "requested {requested}, daemon speaks {daemon}"
        )))
    }
}

const BUS_NAME: &str = "org.namtor.Manager";
/// Object path (same for v1, v2, and v3).
const OBJECT_PATH: &str = "/org/namtor/Manager";

/// How long a call waits for the daemon's answer on a connection this client
/// makes, before it fails with [`ManagerError::DaemonUnavailable`].
///
/// zbus waits for ever unless told otherwise, so a daemon that is alive and
/// has stopped answering used to hang its caller for good (issue #45). The
/// limit is one for the whole connection, and the longest answer a healthy
/// daemon takes is `Unlock`'s: it gives the person 120 s to answer the
/// password dialog and then says so itself. The half minute on top keeps
/// that answer, which says why, ahead of this limit, which cannot.
///
/// Everything else the daemon does takes seconds at most. A caller that
/// cannot wait this long for one of those has to keep its own time, off the
/// thread it must not block.
pub const METHOD_TIMEOUT: Duration = Duration::from_secs(150);

/// Live system-bus client. Construct via [`DbusManagerClient::connect`].
pub struct DbusManagerClient {
    conn: Connection,
    /// Latest progress signal per session id, populated by the signal
    /// listener and drained by `poll_progress`.
    progress_cache: Mutex<HashMap<String, EnrollmentProgress>>,
    /// What `set_pam_service_enabled` runs: not the daemon, which may not
    /// write /etc/pam.d (see [`crate::pam_edit`]).
    pam_editor: Box<dyn PamEditor>,
}

impl DbusManagerClient {
    /// Connect to the **system** bus and shake hands with the daemon,
    /// starting it if it is installed but not running.
    ///
    /// Returns [`ManagerError::DaemonUnavailable`] if the bus itself is
    /// unreachable or the daemon could not be started,
    /// [`ManagerError::ServiceNotRegistered`] if the bus has no daemon to
    /// start, and [`ManagerError::IncompatibleVersion`] if the daemon speaks
    /// another contract.
    ///
    /// The connection is what `Connection::system()` makes, with a limit on
    /// how long a call waits ([`METHOD_TIMEOUT`]). zbus takes that limit
    /// from the builder only, hence the builder here.
    pub fn connect() -> ManagerResult<Self> {
        let bus = zbus::blocking::connection::Builder::system()
            .map_err(|e| ManagerError::DaemonUnavailable(format!("system bus: {e}")))?;
        Self::connect_with(bus)
    }

    /// The rest of [`DbusManagerClient::connect`], on a bus the caller names:
    /// connect to it with [`METHOD_TIMEOUT`] for a limit on every call, then
    /// shake hands with the daemon.
    pub fn connect_with(bus: zbus::blocking::connection::Builder<'_>) -> ManagerResult<Self> {
        let conn = bus
            .method_timeout(METHOD_TIMEOUT)
            .build()
            .map_err(|e| ManagerError::DaemonUnavailable(format!("system bus: {e}")))?;
        Self::connect_over(conn)
    }

    /// How long a call on this client's connection waits for its answer, if
    /// it gives up at all.
    pub fn method_timeout(&self) -> Option<Duration> {
        self.conn.method_timeout()
    }

    /// Connect, then unlock: what an interactive tool does when it starts.
    ///
    /// Fails with [`ManagerError::Denied`] when the user does not
    /// authenticate; the daemon is reachable then, and trying again asks
    /// again. Fails with [`ManagerError::UnlockUnavailable`] when there was
    /// nobody to ask; the daemon is reachable then too, and trying again
    /// does not help by itself. See [`Self::unlock`].
    pub fn connect_unlocked() -> ManagerResult<Self> {
        let client = Self::connect()?;
        client.unlock()?;
        Ok(client)
    }

    /// Unlock the manager for this connection (`org.namtor.Access1.Unlock`).
    ///
    /// The daemon asks the user to authenticate as an administrator; the
    /// desktop's polkit agent shows the password dialog, and this call
    /// returns when it has been answered. A yes holds for as long as this
    /// connection lives, so one unlock covers everything the caller does
    /// afterwards. Until then every method that changes something fails with
    /// [`ManagerError::Challenge`]. root needs no unlock.
    ///
    /// - [`ManagerError::Denied`]: somebody decided, and the answer is no: a
    ///   wrong password, a dismissed dialog, a polkit rule that refuses.
    /// - [`ManagerError::UnlockUnavailable`]: nobody could be asked: no
    ///   polkit agent in the session, no polkit, or a dialog nobody
    ///   answered in time.
    /// - [`ManagerError::State`]: this connection already has an unlock
    ///   waiting for its dialog, or too many callers have; refused at once.
    /// - [`ManagerError::IncompatibleVersion`]: the daemon is older than this
    ///   client and has no unlock interface.
    pub fn unlock(&self) -> ManagerResult<()> {
        self.conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_ACCESS),
                "Unlock",
                &(),
            )
            .map(|_reply| ())
            .map_err(|e| map_missing_interface(e, INTERFACE_ACCESS))
    }

    /// The handshake half of [`DbusManagerClient::connect`], on a bus
    /// connection the caller made.
    pub fn connect_over(conn: Connection) -> ManagerResult<Self> {
        let client = Self::from_connection(conn);
        // The handshake is addressed to the daemon's well-known name, and
        // that is what starts it: the daemon runs on demand, so after an
        // install or a boot nothing owns the name until a message for it
        // reaches the bus. Do not look the name up first. `ListNames` and
        // `NameHasOwner` answer "is it running", which is "no" in exactly the
        // case this call exists to fix, and asking them instead of the daemon
        // left the settings app reporting it unreachable until something
        // else started it.
        //
        // Reaching the daemon says it is there, not that it speaks the
        // contract this build was compiled against. A v3 session driven
        // against a daemon that does not export v3 fails one method at a
        // time, as a string in an error banner; negotiating here turns that
        // into one honest "version mismatch" with a Retry button.
        client.negotiate_v3(crate::types::API_VERSION_V3)?;
        Ok(client)
    }

    /// Build a client from an existing connection (used by hermetic tests
    /// that spawn a p2p fake bus instead of the system bus).
    pub fn from_connection(conn: zbus::blocking::Connection) -> Self {
        Self {
            conn,
            progress_cache: Mutex::new(HashMap::new()),
            pam_editor: Box::new(Pkexec::default()),
        }
    }

    /// Switch PAM services with `editor` instead of pkexec.
    pub fn with_pam_editor(mut self, editor: impl PamEditor + 'static) -> Self {
        self.pam_editor = Box::new(editor);
        self
    }

    fn call<R, B>(&self, method: &str, body: &B) -> ManagerResult<R>
    where
        R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type + 'static,
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let msg = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_V1),
                method,
                body,
            )
            .map_err(map_zbus_error)?;
        msg.body()
            .deserialize::<R>()
            .map_err(|e| ManagerError::Transport(format!("{method} body: {e}")))
    }

    fn call_v2<R, B>(&self, method: &str, body: &B) -> ManagerResult<R>
    where
        R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type + 'static,
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let msg = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_V2),
                method,
                body,
            )
            .map_err(map_zbus_error)?;
        msg.body()
            .deserialize::<R>()
            .map_err(|e| ManagerError::Transport(format!("{method} body: {e}")))
    }

    /// Read the `ApiVersion` property of `org.namtor.Manager3` through the
    /// standard `org.freedesktop.DBus.Properties` interface.
    fn v3_api_version(&self) -> ManagerResult<u32> {
        let msg = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(INTERFACE_V3, "ApiVersion"),
            )
            .map_err(map_missing_v3)?;
        let value: zbus::zvariant::OwnedValue = msg
            .body()
            .deserialize()
            .map_err(|e| ManagerError::Transport(format!("ApiVersion body: {e}")))?;
        u32::try_from(&value)
            .map_err(|e| ManagerError::Transport(format!("ApiVersion is not a u32: {e}")))
    }

    fn call_v3<R, B>(&self, method: &str, body: &B) -> ManagerResult<R>
    where
        R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type + 'static,
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let msg = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_V3),
                method,
                body,
            )
            .map_err(map_zbus_error)?;
        msg.body()
            .deserialize::<R>()
            .map_err(|e| ManagerError::Transport(format!("{method} body: {e}")))
    }

    fn call_unit<B>(&self, method: &str, body: &B) -> ManagerResult<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let _body: () = self.call::<(), _>(method, body)?;
        Ok(())
    }
}

/// A daemon that does not export `org.namtor.Manager3` at all is a version
/// mismatch, not a transport failure.
///
/// The distinction is what the user is told: `IncompatibleVersion` carries a
/// recovery hint that says to restart the daemon and, failing that, that the
/// two packages are from different releases. `Transport` says the daemon
/// could not be reached, which sends the reader to look for a daemon that is
/// in fact running and answering.
fn map_missing_v3(e: zbus::Error) -> ManagerError {
    const MISSING: &[&str] = &[
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.UnknownMethod",
        "org.freedesktop.DBus.Error.UnknownProperty",
        "org.freedesktop.DBus.Error.UnknownObject",
    ];
    if let zbus::Error::MethodError(name, _, _) = &e {
        if MISSING.contains(&name.as_str()) {
            return ManagerError::IncompatibleVersion(format!(
                "the daemon does not export {INTERFACE_V3} (this build speaks v{})",
                crate::types::API_VERSION_V3
            ));
        }
    }
    map_zbus_error(e)
}

/// A daemon that does not export one of the interfaces beside the versioned
/// ones (`Access1`, `Preview1`, `Test1`) is an older daemon than this client:
/// the app was updated and the daemon it reaches is still the one that was
/// running. The v3 handshake cannot tell, because those interfaces were added
/// without changing the v3 contract. Reported as the version mismatch it is,
/// whose remedy is to restart the daemon, rather than as a connection that
/// failed (issue #60).
fn map_missing_interface(e: zbus::Error, interface: &str) -> ManagerError {
    const MISSING: &[&str] = &[
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.UnknownMethod",
    ];
    if let zbus::Error::MethodError(name, _, _) = &e {
        if MISSING.contains(&name.as_str()) {
            return ManagerError::IncompatibleVersion(format!(
                "the daemon does not export {interface}"
            ));
        }
    }
    map_zbus_error(e)
}

fn map_zbus_error(e: zbus::Error) -> ManagerError {
    match &e {
        zbus::Error::MethodError(name, detail, _reply) => {
            let detail = detail
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| e.to_string());
            map_error_name(name.as_str(), detail)
                .unwrap_or_else(|| ManagerError::Transport(e.to_string()))
        }
        // The connection's limit on a call ([`METHOD_TIMEOUT`]) ran out: the
        // daemon has the call and has not answered it. That is the daemon
        // not being available, whose remedy is to look at the daemon; zbus's
        // own words for it are "I/O error: timed out".
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            ManagerError::DaemonUnavailable("the daemon did not answer in time".into())
        }
        _ => ManagerError::Transport(e.to_string()),
    }
}

/// What a D-Bus error reply means, by its name. `None` for a name this
/// client has no meaning for.
fn map_error_name(name: &str, detail: String) -> Option<ManagerError> {
    Some(match name {
        "org.namtor.Error.Denied" => ManagerError::Denied(detail),
        "org.namtor.Error.Challenge" => ManagerError::Challenge(detail),
        "org.namtor.Error.NotFound" => ManagerError::NotFound(detail),
        "org.namtor.Error.Exists" => ManagerError::Exists(detail),
        "org.namtor.Error.SessionNotFound" => ManagerError::SessionNotFound(detail),
        "org.namtor.Error.SessionBusy" => ManagerError::SessionBusy(detail),
        "org.namtor.Error.State" => ManagerError::State(detail),
        "org.namtor.Error.IncompatibleVersion" => ManagerError::IncompatibleVersion(detail),
        "org.namtor.Error.CameraBusy" => ManagerError::CameraBusy(detail),
        "org.namtor.Error.UnlockUnavailable" => ManagerError::UnlockUnavailable(detail),
        "org.namtor.Error.Unsupported" => ManagerError::Unsupported(detail),
        "org.namtor.Error.Rollback" => ManagerError::Rollback(detail),
        "org.namtor.Error.Conflict" => ManagerError::Conflict(detail),
        "org.freedesktop.DBus.Error.ServiceUnknown" => ManagerError::ServiceNotRegistered,
        name if bus_could_not_reach_the_daemon(name) => ManagerError::DaemonUnavailable(detail),
        _ => return None,
    })
}

/// Whether an error is the bus reporting that the daemon could not be
/// started, or went away before it answered — as opposed to an answer from
/// the daemon, or a name the bus has nothing to start for (`ServiceUnknown`).
///
/// The two bus implementations name a failed start differently. dbus-broker
/// answers `NameHasNoOwner` ("Could not activate remote peer …"). dbus-daemon
/// answers one of `Spawn.*` when it ran the daemon itself, `TimedOut` when it
/// gave up waiting, and passes systemd's own error through when it delegated
/// the start. Both answer `NoReply` for a daemon that died mid-call.
fn bus_could_not_reach_the_daemon(error_name: &str) -> bool {
    error_name.starts_with("org.freedesktop.DBus.Error.Spawn.")
        || error_name.starts_with("org.freedesktop.systemd1.")
        || matches!(
            error_name,
            "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.TimedOut"
        )
}

impl ManagerClient for DbusManagerClient {
    fn list_profiles(&self) -> ManagerResult<Vec<ProfileInfo>> {
        self.call::<Vec<ProfileInfo>, _>("ListProfiles", &())
    }

    fn start_enrollment(&self, uid: u32, name: &str) -> ManagerResult<SessionId> {
        let raw: String = self.call::<String, _>("StartEnrollment", &(uid, name))?;
        Ok(SessionId(raw))
    }

    fn cancel_enrollment(&self, session: &SessionId) -> ManagerResult<()> {
        self.call_unit("CancelEnrollment", &session.0.clone())
    }

    fn commit_profile(&self, session: &SessionId) -> ManagerResult<String> {
        self.call::<String, _>("CommitProfile", &session.0.clone())
    }

    fn review_profile(&self, uid: u32, id: &ProfileId) -> ManagerResult<ReviewOutcome> {
        self.call::<ReviewOutcome, _>("ReviewProfile", &(uid, id.0.clone()))
    }

    fn rename_profile(&self, uid: u32, id: &ProfileId, new_name: &str) -> ManagerResult<()> {
        self.call_unit("RenameProfile", &(uid, id.0.clone(), new_name.to_string()))
    }

    fn enable_profile(&self, uid: u32, id: &ProfileId, enabled: bool) -> ManagerResult<()> {
        self.call_unit("EnableProfile", &(uid, id.0.clone(), enabled))
    }

    fn delete_profile(&self, uid: u32, id: &ProfileId) -> ManagerResult<()> {
        self.call_unit("DeleteProfile", &(uid, id.0.clone()))
    }

    fn merge_profiles(&self, uid: u32, src: &ProfileId, dst: &ProfileId) -> ManagerResult<()> {
        self.call_unit("MergeProfiles", &(uid, src.0.clone(), dst.0.clone()))
    }

    fn replace_profile(&self, uid: u32, id: &ProfileId, name: &str) -> ManagerResult<()> {
        self.call_unit("ReplaceProfile", &(uid, id.0.clone(), name.to_string()))
    }

    fn get_status(&self) -> ManagerResult<StatusReport> {
        self.call::<StatusReport, _>("GetStatus", &())
    }

    fn poll_progress(&self, session: &SessionId) -> ManagerResult<Option<EnrollmentProgress>> {
        let cache = self
            .progress_cache
            .lock()
            .map_err(|e| ManagerError::Transport(format!("cache lock: {e}")))?;
        Ok(cache.get(&session.0).cloned())
    }

    // v2 methods — org.namtor.Manager2

    fn list_pam_services(&self) -> ManagerResult<Vec<PamServiceInfo>> {
        self.call_v2::<Vec<PamServiceInfo>, _>("ListPamServices", &())
    }

    fn set_pam_service_enabled(&self, service_id: &str, enabled: bool) -> ManagerResult<bool> {
        self.pam_editor
            .set_enabled(service_id, enabled)
            .map(|()| true)
    }

    fn get_protection_status(&self) -> ManagerResult<ProtectionStatus> {
        self.call_v2::<ProtectionStatus, _>("GetProtectionStatus", &())
    }

    // v3 methods — org.namtor.Manager3

    fn start_enrollment_v3(&self, uid: u32, name: &str) -> ManagerResult<SessionId> {
        let raw: String = self.call_v3::<String, _>("StartEnrollment", &(uid, name))?;
        Ok(SessionId(raw))
    }

    fn stop_enrollment_v3(&self, session: &str) -> ManagerResult<()> {
        let _body: () = self.call_v3::<(), _>("StopEnrollment", &session.to_string())?;
        Ok(())
    }

    fn resume_enrollment_v3(&self, session: &str) -> ManagerResult<()> {
        let _body: () = self.call_v3::<(), _>("ResumeEnrollment", &session.to_string())?;
        Ok(())
    }

    fn review_enrollment_v3(&self, session: &str) -> ManagerResult<EnrollmentReviewV3> {
        self.call_v3::<EnrollmentReviewV3, _>("ReviewEnrollment", &session.to_string())
    }

    fn commit_profile_v3(&self, session: &str) -> ManagerResult<ProfileId> {
        let raw: String = self.call_v3::<String, _>("CommitProfile", &session.to_string())?;
        Ok(ProfileId(raw))
    }

    fn cancel_enrollment_v3(&self, session: &str) -> ManagerResult<()> {
        let _body: () = self.call_v3::<(), _>("CancelEnrollment", &session.to_string())?;
        Ok(())
    }

    fn poll_progress_v3(&self, session: &str) -> ManagerResult<Option<EnrollmentProgressV3>> {
        let (has_progress, progress): (bool, EnrollmentProgressV3) =
            self.call_v3::<(bool, EnrollmentProgressV3), _>(
                "PollProgress",
                &(session.to_string(),),
            )?;
        if has_progress {
            Ok(Some(progress))
        } else {
            Ok(None)
        }
    }

    fn negotiate_v3(&self, version: u32) -> ManagerResult<u32> {
        // `org.namtor.Manager3` has no `NegotiateVersion` method and never
        // has: the frozen contract
        // (`namtor_daemon::manager::contract::INTROSPECTION_XML_V3`) declares
        // seven methods and a read-only `ApiVersion` property, and the
        // property is the handshake. Calling the method returned
        // `UnknownMethod` against any real daemon; nothing in the app called
        // it, so the suite stayed green against a fake that answered it.
        let daemon = self.v3_api_version()?;
        decide_v3_version(daemon, version)
    }

    // Preview — org.namtor.Preview1

    fn preview_frame(&self, session: &SessionId) -> ManagerResult<Option<PreviewFrame>> {
        let reply = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_PREVIEW),
                "GetFrame",
                &session.0,
            )
            .map_err(|e| map_missing_interface(e, INTERFACE_PREVIEW))?;
        let (width, height, pixels): (u32, u32, Vec<u8>) = reply
            .body()
            .deserialize()
            .map_err(|e| ManagerError::Transport(format!("GetFrame body: {e}")))?;
        PreviewFrame::from_wire(width, height, pixels)
    }

    // Recognition test — org.namtor.Test1

    fn test_recognition(&self, uid: u32) -> ManagerResult<RecognitionReport> {
        let reply = self
            .conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_TEST),
                "Recognize",
                &uid,
            )
            .map_err(|e| map_missing_interface(e, INTERFACE_TEST))?;
        let (verdict, similarity, accept_from, liveness): (String, u32, u32, String) = reply
            .body()
            .deserialize()
            .map_err(|e| ManagerError::Transport(format!("Recognize body: {e}")))?;
        RecognitionReport::from_wire(&verdict, similarity, accept_from, &liveness)
    }
}

#[cfg(test)]
mod version_handshake_tests {
    use super::decide_v3_version;
    use crate::types::{ManagerError, API_VERSION_V3};

    /// The only version this build speaks.
    #[test]
    fn an_exact_match_agrees() {
        assert_eq!(
            decide_v3_version(API_VERSION_V3, API_VERSION_V3).unwrap(),
            3
        );
    }

    /// v3 is a new surface, not a superset of v1 or v2. A daemon on an older
    /// contract must be refused, not spoken to as if it were v3 — the
    /// alternative is a session that fails one method at a time.
    #[test]
    fn an_older_daemon_is_refused_rather_than_guessed_at() {
        for daemon in [1, 2] {
            let err = decide_v3_version(daemon, API_VERSION_V3).unwrap_err();
            let msg = match err {
                ManagerError::IncompatibleVersion(m) => m,
                other => panic!("expected IncompatibleVersion, got {other:?}"),
            };
            assert!(msg.contains("3"), "{msg}");
            assert!(msg.contains(&daemon.to_string()), "{msg}");
        }
    }

    /// A newer daemon is equally refused: it may have changed the contract
    /// under the same method names.
    #[test]
    fn a_newer_daemon_is_refused_too() {
        assert!(matches!(
            decide_v3_version(4, API_VERSION_V3),
            Err(ManagerError::IncompatibleVersion(_))
        ));
    }
}

#[cfg(test)]
mod bus_failure_tests {
    //! What the bus says when it cannot hand a call to the daemon, word for
    //! word as the two bus implementations say it. The dbus-broker replies
    //! were captured from dbus-broker 37; the dbus-daemon ones are also
    //! produced live by `tests/connect_activates_the_daemon.rs`.

    use super::map_error_name;
    use crate::types::ManagerError;

    /// The daemon could ask nobody to unlock. Its own name, and neither of
    /// the two it could be taken for: a refusal, or a daemon that is gone.
    #[test]
    fn an_unlock_nobody_could_be_asked_for_keeps_its_own_meaning() {
        let said = "no authentication agent is running in this session";
        assert_eq!(
            map_error_name("org.namtor.Error.UnlockUnavailable", said.to_string()),
            Some(ManagerError::UnlockUnavailable(said.to_string()))
        );
        assert_eq!(
            map_error_name("org.namtor.Error.Denied", "org.namtor.manage".to_string()),
            Some(ManagerError::Denied("org.namtor.manage".to_string()))
        );
    }

    fn unavailable_detail(name: &str, detail: &str) -> String {
        match map_error_name(name, detail.to_string()) {
            Some(ManagerError::DaemonUnavailable(d)) => d,
            other => panic!("{name}: expected DaemonUnavailable, got {other:?}"),
        }
    }

    /// dbus-broker, asked to start a daemon whose unit will not start.
    #[test]
    fn dbus_broker_failing_to_start_the_daemon_is_unavailable() {
        let said = "Could not activate remote peer 'org.namtor.Manager': \
                    activation request failed: unknown unit";
        let detail = unavailable_detail("org.freedesktop.DBus.Error.NameHasNoOwner", said);
        assert!(detail.contains(said), "the bus's account is kept: {detail}");
    }

    /// dbus-daemon starting the daemon itself: every way the child can fail
    /// is a name under `Spawn`, and giving up waiting is `TimedOut`.
    #[test]
    fn dbus_daemon_failing_to_start_the_daemon_is_unavailable() {
        for name in [
            "org.freedesktop.DBus.Error.Spawn.ChildExited",
            "org.freedesktop.DBus.Error.Spawn.ChildSignaled",
            "org.freedesktop.DBus.Error.Spawn.ExecFailed",
            "org.freedesktop.DBus.Error.TimedOut",
        ] {
            let detail = unavailable_detail(name, "Process org.namtor.Manager exited");
            assert!(
                detail.contains("Process org.namtor.Manager exited"),
                "{detail}"
            );
        }
    }

    /// dbus-daemon delegating to systemd passes systemd's refusal through
    /// under systemd's own name.
    #[test]
    fn systemd_refusing_to_start_the_daemon_is_unavailable() {
        unavailable_detail(
            "org.freedesktop.systemd1.NoSuchUnit",
            "Unit namtor-daemon.service not found.",
        );
    }

    /// The daemon was there and went away before it answered.
    #[test]
    fn a_daemon_that_dies_before_answering_is_unavailable() {
        unavailable_detail(
            "org.freedesktop.DBus.Error.NoReply",
            "Message recipient disconnected from message bus without replying",
        );
    }

    /// Nothing to start is a different condition with a different remedy.
    #[test]
    fn a_name_the_bus_cannot_start_is_not_registered() {
        assert!(matches!(
            map_error_name(
                "org.freedesktop.DBus.Error.ServiceUnknown",
                "The name is not activatable".into()
            ),
            Some(ManagerError::ServiceNotRegistered)
        ));
    }

    /// An answer from the daemon is never a failure to reach it.
    #[test]
    fn the_daemons_own_errors_keep_their_meaning() {
        assert!(matches!(
            map_error_name("org.namtor.Error.Denied", "org.namtor.configure".into()),
            Some(ManagerError::Denied(_))
        ));
        assert!(map_error_name("org.example.Error.Other", String::new()).is_none());
    }
}
