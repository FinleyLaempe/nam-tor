// SPDX-License-Identifier: GPL-3.0-only
//! Who may change things through the `org.namtor.Manager` D-Bus interfaces
//! (spec §9.1, issue #43).
//!
//! The rule is **one unlock per connection**. A client asks to be unlocked
//! (`org.namtor.Access1.Unlock`); the daemon asks polkit about that caller,
//! for the single action the package declares ([`action::MANAGE`]), with user
//! interaction allowed, so the session's polkit agent puts up the password
//! dialog. A yes is remembered under the caller's unique bus name until that
//! name leaves the bus. From then on the caller may do everything; until
//! then it may change nothing, its own face profile included — adding a face
//! to an account adds a way into it.
//!
//! Two [`PolkitAuthority`](crate::dbus::PolkitAuthority) implementations:
//!
//! - [`SystemPolkit`] — the real one.
//!
//!   - [`check`](PolkitAuthority::check) is answered from memory: `Allowed`
//!     for root and for an unlocked caller, `Challenge` for one that has not
//!     unlocked. It never contacts polkit, so a method call cannot raise a
//!     dialog, and a caller that polls costs a set lookup rather than a
//!     polkit round trip.
//!   - [`ask_unlock`](PolkitAuthority::ask_unlock) is the one place polkit
//!     is asked: `CheckAuthorization(subject, action_id, details, flags,
//!     cancellation_id)` on `org.freedesktop.PolicyKit1.Authority`, with
//!     `flags = AllowUserInteraction`. The call blocks while the dialog is
//!     up, for at most [`UNLOCK_TIMEOUT`], so the bus service makes it on a
//!     thread of its own (issue #56). Anything but `is_authorized` — a wrong
//!     password, a dismissed dialog, a rule that says no, a D-Bus error, no
//!     polkit at all — leaves the caller locked (fail closed), and the
//!     answer says which kind it was: somebody said no, or nobody could be
//!     asked ([`UnlockAnswer`]).
//!   - [`cancel_unlock`](PolkitAuthority::cancel_unlock) withdraws a
//!     question nobody is waiting for any more, which takes its dialog down.
//!   - [`remember`](PolkitAuthority::remember) records a yes, and
//!     [`forget`](PolkitAuthority::forget) drops a caller that left the bus.
//!     Asking does not remember: whoever asked first makes sure the caller
//!     has not left meanwhile.
//!
//!   **Why the unlock is tied to the bus name.** The unique connection name
//!   comes from the bus daemon (`resolve_peer_identity`), cannot be forged by
//!   the peer and is never handed out twice, so an unlock cannot be inherited
//!   by another process of the same user or by a later one.
//!
//!   **root** needs no unlock: it can already do anything to the machine,
//!   and `sudo namtor-cli …` has no session agent to answer a dialog.
//!
//!   **Socket peers** (the PAM module, `bus_name == ""`) are refused
//!   outright, whatever their uid: this path is for D-Bus clients.
//!
//!   **The daemon must own the action.** It runs as the system user `namtor`
//!   and asks about a subject that is somebody else. polkit answers that only
//!   for root and for an action's owner
//!   (`org.freedesktop.policykit.owner`), and rejects everybody else with
//!   "Only trusted callers … can use CheckAuthorization() for subjects
//!   belonging to other identities". Until #43 the policy carried no such
//!   annotation, and every privileged operation was denied with no prompt.
//!
//! - [`StubPolkit`] — deterministic stub for tests that exercise D-Bus
//!   mechanics and profile persistence, not real authorization. Root is admin,
//!   self-enrollment is allowed for own uid, everything else is denied.
//
// allow: SIZE_OK — one cohesive authorization module. Splitting
// SystemPolkit/StubPolkit into separate files would fragment the
// PolkitAuthority implementations and their shared test harness (MockPolkit,
// peer helpers).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use zbus::zvariant::Value;

use crate::dbus::{
    action, AuthzDecision, NobodyToAsk, PeerIdentity, PolkitAuthority, UnlockAnswer,
};

const POLKIT_BUS_NAME: &str = "org.freedesktop.PolicyKit1";
const POLKIT_OBJECT_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const POLKIT_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// `CheckAuthorizationFlags.AllowUserInteraction`: polkit may ask the
/// subject's session agent to authenticate the user, and answers once that
/// is done.
const CHECK_ALLOW_USER_INTERACTION: u32 = 1;

/// The longest an unlock waits for the user to answer the password dialog.
/// A thread of the daemon and a question at polkit are held for as long, so
/// a dialog nobody answers must not hold them for ever.
pub const UNLOCK_TIMEOUT: Duration = Duration::from_secs(120);

/// The error polkit answers a `CheckAuthorization` with that was cancelled.
const POLKIT_ERROR_CANCELLED: &str = "org.freedesktop.PolicyKit1.Error.Cancelled";

/// Set in the details of polkit's answer when the user dismissed the
/// dialog, as opposed to failing to authenticate.
const POLKIT_DETAIL_DISMISSED: &str = "polkit.dismissed";

/// Real polkit authority backed by `org.freedesktop.PolicyKit1.Authority` on
/// the system bus.
///
/// Construct with [`SystemPolkit::default`] in production (connects to the
/// system bus, fails closed if unavailable) or [`SystemPolkit::for_testing`]
/// in tests (simulates a missing authority). Clones share one memory of who
/// has unlocked: the daemon's services each hold a clone, and an unlock
/// through one counts for all.
#[derive(Clone)]
pub struct SystemPolkit {
    conn: Option<zbus::blocking::Connection>,
    /// Unique bus names of the callers that have unlocked.
    unlocked: Arc<Mutex<HashSet<String>>>,
}

impl SystemPolkit {
    /// Simulate a missing polkit authority (no system bus / no polkitd).
    /// Nobody can unlock; root still needs no unlock.
    pub fn for_testing() -> Self {
        Self {
            conn: None,
            unlocked: Arc::default(),
        }
    }

    /// Point the authority at an arbitrary connection.
    ///
    /// Without this the only constructors are the real system bus and
    /// `for_testing`, whose `None` returns before the D-Bus call — so the
    /// subject that goes out and the result that comes back were serialised
    /// and deserialised by no test. A mismatch there refuses every unlock
    /// with no prompt, which is indistinguishable from a polkit rule saying
    /// no.
    ///
    /// **This is for tests only** — production uses [`Self::default`].
    pub fn with_connection(conn: zbus::blocking::Connection) -> Self {
        Self {
            conn: Some(conn),
            unlocked: Arc::default(),
        }
    }

    /// Record `bus_name` as unlocked without asking polkit, for tests of
    /// what an unlocked caller may do. The real path is
    /// [`ask_unlock`](PolkitAuthority::ask_unlock) and then
    /// [`remember`](PolkitAuthority::remember).
    #[cfg(test)]
    pub(crate) fn unlock_for_testing(&self, bus_name: &str) {
        self.unlocked().insert(bus_name.to_string());
    }

    fn unlocked(&self) -> MutexGuard<'_, HashSet<String>> {
        // A poisoned lock means a panic while the set was held; the set is
        // only ever inserted into or removed from, so it is still coherent.
        self.unlocked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// root, or a caller that has unlocked.
    fn may_manage(&self, peer: &PeerIdentity) -> bool {
        peer.uid == 0 || self.unlocked().contains(&peer.bus_name)
    }
}

impl Default for SystemPolkit {
    /// Connect to the system bus for polkit. If the bus is unavailable,
    /// nobody but root can manage anything.
    fn default() -> Self {
        let conn = zbus::blocking::connection::Builder::system()
            .and_then(|builder| builder.method_timeout(UNLOCK_TIMEOUT).build())
            .ok();
        if conn.is_none() {
            tracing::warn!("system bus unavailable — nobody but root can unlock the manager");
        }
        Self {
            conn,
            unlocked: Arc::default(),
        }
    }
}

impl std::fmt::Debug for SystemPolkit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemPolkit")
            .field("connected", &self.conn.is_some())
            .finish()
    }
}

impl PolkitAuthority for SystemPolkit {
    fn check(&self, _action_id: &str, peer: &PeerIdentity, _target_uid: u32) -> AuthzDecision {
        if peer.bus_name.is_empty() {
            return AuthzDecision::Denied;
        }
        if self.may_manage(peer) {
            AuthzDecision::Allowed
        } else {
            AuthzDecision::Challenge
        }
    }

    fn ask_unlock(&self, peer: &PeerIdentity, request: &str) -> UnlockAnswer {
        if peer.bus_name.is_empty() {
            return UnlockAnswer::Refused;
        }
        if self.may_manage(peer) {
            return UnlockAnswer::Granted;
        }
        let Some(conn) = &self.conn else {
            return UnlockAnswer::Unavailable(NobodyToAsk::NoPolkit);
        };

        let subject = build_subject(&peer.bus_name);
        let details: HashMap<String, String> = HashMap::new();

        let reply = conn.call_method(
            Some(POLKIT_BUS_NAME),
            POLKIT_OBJECT_PATH,
            Some(POLKIT_INTERFACE),
            "CheckAuthorization",
            &(
                subject,
                action::MANAGE,
                details,
                CHECK_ALLOW_USER_INTERACTION,
                request,
            ),
        );

        let msg = match reply {
            Ok(msg) => msg,
            Err(e) if is_cancelled(&e) => {
                tracing::debug!(request, "polkit CheckAuthorization was withdrawn");
                return UnlockAnswer::Unavailable(NobodyToAsk::Withdrawn);
            }
            Err(e) => {
                tracing::warn!(error = %e, action = action::MANAGE, "polkit CheckAuthorization failed");
                // If the call gave up waiting, the dialog is still on the
                // user's screen: take it down. With nothing pending this is
                // an error polkit returns at once, and of no interest.
                self.cancel_unlock(request);
                return UnlockAnswer::Unavailable(if is_timeout(&e) {
                    NobodyToAsk::TimedOut
                } else {
                    NobodyToAsk::NoPolkit
                });
            }
        };
        match msg
            .body()
            .deserialize::<(bool, bool, HashMap<String, String>)>()
        {
            Ok((true, _, _)) => UnlockAnswer::Granted,
            // "The subject could be authorized if more information was
            // provided, and […] no suitable authentication agent was
            // available": with interaction allowed, a challenge that comes
            // back is one nobody put to the user.
            Ok((false, true, _)) => {
                tracing::warn!(
                    uid = peer.uid,
                    "unlock: the caller's session has no polkit authentication agent"
                );
                UnlockAnswer::Unavailable(NobodyToAsk::NoAgent)
            }
            Ok((false, false, details)) => {
                tracing::info!(
                    uid = peer.uid,
                    dismissed = details.contains_key(POLKIT_DETAIL_DISMISSED),
                    "unlock refused"
                );
                UnlockAnswer::Refused
            }
            Err(e) => {
                tracing::warn!(error = %e, "polkit answered in a shape this daemon cannot read");
                UnlockAnswer::Unavailable(NobodyToAsk::NoPolkit)
            }
        }
    }

    /// Sent without waiting for a reply. There is nothing in the reply this
    /// daemon needs, and waiting for one on this connection is bounded only
    /// by [`UNLOCK_TIMEOUT`]: whoever cancels (the thread that watches for
    /// clients leaving the bus, for one) would be held as long as the dialog
    /// it is trying to take down. It has to go out on this connection, too:
    /// polkit knows a question by its id and by who asked it.
    fn cancel_unlock(&self, request: &str) {
        let Some(conn) = &self.conn else {
            return;
        };
        let sent = zbus::Message::method_call(POLKIT_OBJECT_PATH, "CancelCheckAuthorization")
            .and_then(|m| m.destination(POLKIT_BUS_NAME))
            .and_then(|m| m.interface(POLKIT_INTERFACE))
            .and_then(|m| m.with_flags(zbus::message::Flags::NoReplyExpected))
            .and_then(|m| m.build(&(request,)))
            .and_then(|msg| conn.send(&msg));
        if let Err(e) = sent {
            tracing::warn!(error = %e, request, "polkit CancelCheckAuthorization could not be sent");
        }
    }

    fn remember(&self, bus_name: &str) {
        self.unlocked().insert(bus_name.to_string());
    }

    fn forget(&self, bus_name: &str) {
        self.unlocked().remove(bus_name);
    }
}

/// Whether polkit ended the check because it was cancelled.
fn is_cancelled(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _) if name.as_str() == POLKIT_ERROR_CANCELLED)
}

/// Whether the call gave up waiting for polkit's reply.
fn is_timeout(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut)
}

/// Build the polkit subject struct `(sa{sv})` for a system-bus-name subject.
/// Polkit resolves the uid/pid from the bus name via the bus daemon — the
/// daemon's `GetConnectionCredentials` is the trusted source, not the `uid`
/// field on [`PeerIdentity`].
fn build_subject(bus_name: &str) -> (String, HashMap<String, Value<'_>>) {
    let mut props = HashMap::new();
    props.insert("name".to_string(), Value::from(bus_name));
    ("system-bus-name".to_string(), props)
}

/// Stub polkit authority for tests: root (uid 0) is admin, self-enrollment is
/// allowed for own uid, everything else is denied. Does not contact polkitd.
#[derive(Debug, Default, Clone, Copy)]
pub struct StubPolkit;

impl PolkitAuthority for StubPolkit {
    fn check(&self, action: &str, peer: &PeerIdentity, target_uid: u32) -> AuthzDecision {
        let admin = peer.uid == 0;
        match action {
            action::ENROLL_SELF if peer.uid == target_uid => AuthzDecision::Allowed,
            action::ENROLL_SELF if admin => AuthzDecision::Allowed,
            action::MANAGE
            | action::ENROLL_OTHER
            | action::DELETE
            | action::CONFIGURE
            | action::CONFIGURE_PAM
                if admin =>
            {
                AuthzDecision::Allowed
            }
            _ => AuthzDecision::Denied,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::{action, ApiError, ManagerService, ProfileApi};
    use crate::manager::store::{NullProfileStore, ProfileStore};
    use std::sync::Arc;

    fn peer(uid: u32) -> PeerIdentity {
        PeerIdentity::for_testing(uid, format!(":1.{}", uid))
    }

    fn peer_no_bus(uid: u32) -> PeerIdentity {
        PeerIdentity::for_testing(uid, String::new())
    }

    // ---- StubPolkit behavior ----

    #[test]
    fn stub_self_enroll_allowed_for_own_uid() {
        let svc = ManagerService::new(StubPolkit);
        let sid = svc.start_enrollment(&peer(1000), 1000, "alice").unwrap();
        assert!(sid.starts_with("sess-"));
    }

    #[test]
    fn stub_other_enroll_denied_for_non_admin() {
        let svc = ManagerService::new(StubPolkit);
        let err = svc.start_enrollment(&peer(1000), 2000, "bob").unwrap_err();
        assert!(matches!(err, ApiError::Denied { .. }));
    }

    #[test]
    fn stub_root_allowed_for_enroll_other() {
        let svc = ManagerService::new(StubPolkit);
        let sid = svc.start_enrollment(&peer(0), 1000, "bob").unwrap();
        assert!(sid.starts_with("sess-"));
    }

    #[test]
    fn stub_delete_requires_admin() {
        let svc = ManagerService::new(StubPolkit);
        let err = svc.delete_profile(&peer(1000), 1000, "x").unwrap_err();
        assert!(matches!(err, ApiError::Denied { .. }));
    }

    #[test]
    fn stub_configure_requires_admin() {
        let svc = ManagerService::new(StubPolkit);
        let err = svc.rename_profile(&peer(1000), 1000, "x", "y").unwrap_err();
        assert!(matches!(err, ApiError::Denied { .. }));
    }

    // ---- SystemPolkit: locked until unlocked ----
    //
    // `for_testing()` has no polkit to ask, so nobody can unlock. That is the
    // state every caller is in before it has unlocked, and the state the
    // daemon is in when polkitd is not there.

    #[test]
    fn a_locked_caller_cannot_enroll_even_its_own_face() {
        // Adding a face to an account adds a way into it. Until #43 the
        // daemon let any process of the logged-in user do it unasked.
        let svc = ManagerService::new(SystemPolkit::for_testing());
        let err = svc
            .start_enrollment(&peer(1000), 1000, "alice")
            .unwrap_err();
        assert!(matches!(err, ApiError::Challenge(_)), "got {err:?}");
    }

    #[test]
    fn a_locked_caller_is_challenged_whatever_it_asks_for() {
        let polkit = SystemPolkit::for_testing();
        for (op, target) in [
            (action::ENROLL_SELF, 1000),
            (action::ENROLL_SELF, 2000),
            (action::ENROLL_OTHER, 1000),
            (action::DELETE, 1000),
        ] {
            assert_eq!(
                polkit.check(op, &peer(1000), target),
                AuthzDecision::Challenge,
                "{op} for uid {target}"
            );
        }
    }

    #[test]
    fn a_socket_peer_is_denied_outright() {
        // Given: a peer identity with an empty bus_name (socket peer, not a
        // D-Bus connection) whose uid matches the target.
        // Then: denied, not challenged — there is nothing it could unlock.
        let polkit = SystemPolkit::for_testing();
        let decision = polkit.check(action::ENROLL_SELF, &peer_no_bus(1000), 1000);
        assert_eq!(decision, AuthzDecision::Denied);
    }

    #[test]
    fn without_polkit_nobody_but_root_can_delete_or_configure() {
        let svc = ManagerService::new(SystemPolkit::for_testing());
        assert!(matches!(
            svc.delete_profile(&peer(1000), 1000, "x").unwrap_err(),
            ApiError::Challenge(_)
        ));
        assert!(matches!(
            svc.rename_profile(&peer(1000), 1000, "x", "y").unwrap_err(),
            ApiError::Challenge(_)
        ));
    }

    #[test]
    fn root_is_not_held_up_by_a_missing_polkit() {
        // `sudo namtor-cli …` on a machine with no polkitd: root gets as far
        // as the operation itself, which fails here for want of a profile.
        let svc = ManagerService::new(SystemPolkit::for_testing());
        let err = svc.delete_profile(&peer(0), 0, "x").unwrap_err();
        assert!(
            !matches!(err, ApiError::Denied { .. } | ApiError::Challenge(_)),
            "root must get past authorization, got {err:?}"
        );
    }

    #[test]
    fn vanished_sender_denied() {
        let svc = ManagerService::new(SystemPolkit::for_testing());
        let err = svc
            .start_enrollment(&peer_no_bus(1000), 1000, "alice")
            .unwrap_err();
        assert!(
            matches!(err, ApiError::Denied { .. }),
            "vanished sender (empty bus_name) must deny, got {err:?}"
        );
    }

    #[test]
    fn vanished_sender_denied_even_for_root() {
        let svc = ManagerService::new(SystemPolkit::for_testing());
        let err = svc
            .start_enrollment(&peer_no_bus(0), 1000, "bob")
            .unwrap_err();
        assert!(
            matches!(err, ApiError::Denied { .. }),
            "vanished sender must deny even for root, got {err:?}"
        );
    }

    #[test]
    fn system_polkit_debug_shows_connected_flag() {
        let connected = SystemPolkit::for_testing();
        let dbg = format!("{:?}", connected);
        assert!(dbg.contains("connected"));
        assert!(dbg.contains("false"));
    }

    // ---- build_subject ----

    #[test]
    fn build_subject_uses_system_bus_name_kind() {
        let (kind, props) = build_subject(":1.42");
        assert_eq!(kind, "system-bus-name");
        let name = expect_str_value(props.get("name"));
        assert_eq!(name, ":1.42");
    }

    #[test]
    fn build_subject_preserves_arbitrary_bus_name() {
        let (kind, props) = build_subject(":42.7");
        assert_eq!(kind, "system-bus-name");
        let name = expect_str_value(props.get("name"));
        assert_eq!(name, ":42.7");
    }

    fn expect_str_value(v: Option<&Value<'_>>) -> String {
        match v {
            Some(Value::Str(s)) => s.as_str().to_string(),
            other => panic!("expected Value::Str, got {other:?}"),
        }
    }

    // ---- Challenge + spoof via a configurable mock ----

    /// Closure-backed polkit for testing the ManagerService → AuthzDecision →
    /// ApiError mapping without a real polkitd.
    struct MockPolkit<F: Fn(&str, &PeerIdentity, u32) -> AuthzDecision>(F);

    impl<F: Fn(&str, &PeerIdentity, u32) -> AuthzDecision> PolkitAuthority for MockPolkit<F> {
        fn check(&self, action: &str, peer: &PeerIdentity, target_uid: u32) -> AuthzDecision {
            (self.0)(action, peer, target_uid)
        }
    }

    #[test]
    fn other_enroll_challenged_when_polkit_says_challenge() {
        let polkit = MockPolkit(|action, peer, target_uid| {
            if action == action::ENROLL_SELF && peer.uid == target_uid {
                AuthzDecision::Allowed
            } else if action == action::ENROLL_OTHER && peer.uid != 0 {
                AuthzDecision::Challenge
            } else if peer.uid == 0 {
                AuthzDecision::Allowed
            } else {
                AuthzDecision::Denied
            }
        });
        let svc = ManagerService::new(polkit);
        let err = svc.start_enrollment(&peer(1000), 2000, "bob").unwrap_err();
        assert!(
            matches!(err, ApiError::Challenge(_)),
            "cross-user enroll by non-admin should be challenged, got {err:?}"
        );
    }

    #[test]
    fn spoof_rejected_when_bus_name_mismatches_uid() {
        // Simulate polkit checking the bus_name's real uid (via the bus
        // daemon) rather than trusting the PeerIdentity.uid field. A peer
        // claiming uid=0 but with a non-root bus_name is denied.
        let polkit = MockPolkit(|_action, peer, _target| {
            // Real polkit resolves uid from bus_name, not from our struct.
            // Here we simulate: ":1.0" is root, everything else is uid 1000.
            let real_uid: u32 = if peer.bus_name == ":1.0" { 0 } else { 1000 };
            if real_uid == 0 {
                AuthzDecision::Allowed
            } else {
                AuthzDecision::Denied
            }
        });
        let svc = ManagerService::new(polkit);

        // Peer claims uid=0 but has a non-root bus_name — polkit sees the
        // real uid from the bus name and denies.
        let spoofed = PeerIdentity::for_testing(0, ":1.999".into());
        let err = svc.start_enrollment(&spoofed, 1000, "bob").unwrap_err();
        assert!(
            matches!(err, ApiError::Denied { .. }),
            "spoofed uid with non-root bus_name must be denied, got {err:?}"
        );
    }

    #[test]
    fn root_with_correct_bus_name_allowed() {
        let polkit = MockPolkit(|_action, peer, _target| {
            let real_uid: u32 = if peer.bus_name == ":1.0" { 0 } else { 1000 };
            if real_uid == 0 {
                AuthzDecision::Allowed
            } else {
                AuthzDecision::Denied
            }
        });
        let svc = ManagerService::new(polkit);
        let legitimate_root = PeerIdentity::for_testing(0, ":1.0".into());
        let sid = svc.start_enrollment(&legitimate_root, 1000, "bob").unwrap();
        assert!(sid.starts_with("sess-"));
    }

    // ---- SystemPolkit with a real store (integration smoke) ----

    #[test]
    fn system_polkit_with_store_fails_closed_on_all_mutations() {
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = ManagerService::new_with_store(SystemPolkit::for_testing(), store);

        // Nobody has unlocked, so nothing may change.
        assert!(matches!(
            svc.start_enrollment(&peer(1000), 2000, "a").unwrap_err(),
            ApiError::Challenge(_)
        ));
        assert!(matches!(
            svc.delete_profile(&peer(1000), 1000, "x").unwrap_err(),
            ApiError::Challenge(_)
        ));
        assert!(matches!(
            svc.rename_profile(&peer(1000), 1000, "x", "y").unwrap_err(),
            ApiError::Challenge(_)
        ));
    }

    #[test]
    fn list_profiles_allowed_without_polkit_check() {
        // ListProfiles is a safe read — it does not call authz() and must
        // work even with a fail-closed polkit (returns caller's own profiles).
        let store: Arc<dyn ProfileStore> = Arc::new(NullProfileStore);
        let svc = ManagerService::new_with_store(SystemPolkit::for_testing(), store);
        let list = svc.list_profiles(&peer(1000)).unwrap();
        assert!(list.is_empty());
    }
}
