// SPDX-License-Identifier: GPL-3.0-only
//! List and remove enrolled profiles.
//!
//! Two modes (USA-13):
//!
//! - **`--daemon` (default)**: calls the daemon's `ListProfiles` / `DeleteProfile`
//!   D-Bus methods on `org.namtor.Manager`. The daemon enforces polkit
//!   authorization and returns the caller's profiles (no raw templates).
//! - **`--local`**: opens the encrypted template store directly. This is the
//!   recovery path for when the daemon is unavailable; it requires filesystem
//!   access to the store and does not go through polkit.

use std::path::Path;
use std::process::ExitCode;

use namtor_store::TemplateStore;

use crate::status::ProfileInfo;
use crate::unlock::{with_unlock, BusUnlock, Lockable, Unlock, UnlockFailure, Unlocking};

/// D-Bus bus name / object path / interface for `org.namtor.Manager` (v1).
const MANAGER_BUS_NAME: &str = "org.namtor.Manager";
const MANAGER_OBJECT_PATH: &str = "/org/namtor/Manager";
const MANAGER_INTERFACE: &str = "org.namtor.Manager";

/// Errors surfaced by a [`ProfileSource`]. The CLI maps each variant to a
/// distinct user-facing message so a transport failure is distinguishable from
/// a daemon-side rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileSourceError {
    Transport(String),
    Daemon(String),
    /// The daemon wants the caller to unlock first (issue #50). What a
    /// [`ProfileSource`] answers; a command sees it only if nothing unlocked
    /// for it.
    Challenge(String),
    /// The call needed the unlock and it could not be had.
    Locked(UnlockFailure),
}

impl std::fmt::Display for ProfileSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProfileSourceError::Transport(m) => write!(f, "daemon unreachable: {m}"),
            ProfileSourceError::Daemon(m) => write!(f, "daemon error: {m}"),
            // Never the D-Bus error as it came: its name is no advice.
            ProfileSourceError::Challenge(_) => {
                write!(f, "{}", UnlockFailure::StillLocked)
            }
            ProfileSourceError::Locked(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for ProfileSourceError {}

impl Lockable for ProfileSourceError {
    fn is_challenge(&self) -> bool {
        matches!(self, Self::Challenge(_))
    }

    fn locked(why: UnlockFailure) -> Self {
        Self::Locked(why)
    }
}

/// Source of profile listings and deletions. Production uses
/// [`DbusProfileSource`]; tests inject a fake implementation.
pub trait ProfileSource {
    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, ProfileSourceError>;
    fn delete_profile(&self, uid: u32, profile_id: &str) -> Result<(), ProfileSourceError>;
}

/// A profile source whose calls unlock the daemon when it asks for that.
/// Listing needs no unlock today; it goes the same way so that it would not
/// be the one command left printing a raw error if that changed.
impl<S: ProfileSource, U: Unlock> ProfileSource for Unlocking<S, U> {
    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, ProfileSourceError> {
        with_unlock(&self.gate, || self.inner.list_profiles())
    }

    fn delete_profile(&self, uid: u32, profile_id: &str) -> Result<(), ProfileSourceError> {
        with_unlock(&self.gate, || self.inner.delete_profile(uid, profile_id))
    }
}

fn classify_dbus_error(e: zbus::Error) -> ProfileSourceError {
    if crate::unlock::is_challenge(&e) {
        return ProfileSourceError::Challenge(e.to_string());
    }
    let msg = e.to_string();
    match e {
        zbus::Error::FDO(boxed) => match *boxed {
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
                ProfileSourceError::Transport(msg)
            }
            _ => ProfileSourceError::Daemon(msg),
        },
        zbus::Error::MethodError(name, _, _)
            if name
                .as_str()
                .starts_with("org.freedesktop.DBus.Error.Service")
                || name.as_str() == "org.freedesktop.DBus.Error.NoReply" =>
        {
            ProfileSourceError::Transport(msg)
        }
        _ => ProfileSourceError::Daemon(msg),
    }
}

/// Production [`ProfileSource`] backed by the system D-Bus
/// `org.namtor.Manager` `ListProfiles` / `DeleteProfile` methods.
pub struct DbusProfileSource {
    proxy: zbus::blocking::Proxy<'static>,
}

impl DbusProfileSource {
    /// Connect to the system bus and bind a proxy to `org.namtor.Manager`
    /// at the canonical object path. Fails if the bus is unreachable.
    pub fn connect() -> Result<Self, ProfileSourceError> {
        let conn = zbus::blocking::Connection::system()
            .map_err(|e| ProfileSourceError::Transport(e.to_string()))?;
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            MANAGER_BUS_NAME,
            MANAGER_OBJECT_PATH,
            MANAGER_INTERFACE,
        )
        .map_err(|e| ProfileSourceError::Transport(e.to_string()))?;
        Ok(Self { proxy })
    }

    /// This source with the daemon's unlock in front of its calls, asked for
    /// on the connection the calls are made on.
    pub fn unlocking(self) -> Unlocking<Self, BusUnlock> {
        let gate = BusUnlock::on(self.proxy.connection());
        Unlocking::new(self, gate)
    }
}

impl ProfileSource for DbusProfileSource {
    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, ProfileSourceError> {
        self.proxy
            .call("ListProfiles", &())
            .map_err(classify_dbus_error)
    }

    fn delete_profile(&self, uid: u32, profile_id: &str) -> Result<(), ProfileSourceError> {
        self.proxy
            .call("DeleteProfile", &(uid, profile_id))
            .map_err(classify_dbus_error)
    }
}

/// Default profile id when the operator does not pass one explicitly.
const DEFAULT_PROFILE_ID: &str = "default";

/// Render a list of profiles for the operator. Carries no biometric payload:
/// only profile id, name, enabled flag, and timestamps.
pub fn render_profile_list(profiles: &[ProfileInfo]) -> String {
    let mut out = String::new();
    if profiles.is_empty() {
        out.push_str("no profiles\n");
        return out;
    }
    out.push_str("profiles:\n");
    for p in profiles {
        let state = if p.enabled { "enabled" } else { "disabled" };
        out.push_str(&format!("  {} — {} ({})\n", p.name, p.id, state));
    }
    out
}

/// The line a command prints when the daemon did not do what was asked: the
/// command, and what went wrong. One line, so that a command that could not
/// be unlocked says what to do and nothing else.
pub fn failure_line(command: &str, e: &ProfileSourceError) -> String {
    format!("{command}: {e}")
}

/// Run `list --daemon`: fetch profiles from the D-Bus source and print them.
pub fn run_list_daemon(source: &dyn ProfileSource) -> ExitCode {
    match source.list_profiles() {
        Ok(profiles) => {
            print!("{}", render_profile_list(&profiles));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", failure_line("list", &e));
            ExitCode::FAILURE
        }
    }
}

/// Run `list --local`: open the store directly and list enrolled uids. This is
/// the recovery path (no daemon required).
pub fn run_list_local(templates_dir: &Path, key_path: &Path) -> ExitCode {
    let store = match TemplateStore::open(templates_dir, key_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("store open failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    match store.list_uids() {
        Ok(uids) if uids.is_empty() => {
            println!("no enrollments");
            ExitCode::SUCCESS
        }
        Ok(uids) => {
            println!("enrolled users:");
            for uid in uids {
                match store.load(uid) {
                    Ok(record) => {
                        println!(
                            "  uid={} ({}) — {} templates, model={}",
                            record.meta.uid,
                            record.meta.username,
                            record.meta.num_templates,
                            record.meta.model_id,
                        );
                    }
                    Err(e) => {
                        println!("  uid={} — error: {e}", uid);
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("list failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Run `remove --daemon`: call `DeleteProfile` on the D-Bus source.
pub fn run_remove_daemon(source: &dyn ProfileSource, uid: u32, profile_id: &str) -> ExitCode {
    match source.delete_profile(uid, profile_id) {
        Ok(()) => {
            println!("removed profile '{}' for uid={uid}", profile_id);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", failure_line("remove", &e));
            ExitCode::FAILURE
        }
    }
}

/// Run `remove --local`: open the store directly and delete all profiles for
/// the uid. This is the recovery path (no daemon required).
pub fn run_remove_local(uid: u32, templates_dir: &Path, key_path: &Path) -> ExitCode {
    let store = match TemplateStore::open(templates_dir, key_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("store open failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    match store.delete(uid) {
        Ok(()) => {
            println!("removed enrollment for uid={uid}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("remove failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Resolve the profile id for the `remove` command. Returns the explicit id
/// when given, or [`DEFAULT_PROFILE_ID`] when omitted.
pub fn resolve_profile_id(id: Option<&str>) -> &str {
    id.unwrap_or(DEFAULT_PROFILE_ID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unlock::FakeGate;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// In-memory fake [`ProfileSource`] for hermetic list/remove tests.
    /// Records every call so tests can assert the D-Bus method was invoked.
    struct FakeProfileSource {
        calls: Arc<Mutex<Vec<String>>>,
        profiles: Vec<ProfileInfo>,
        fail_with_transport: bool,
        /// While set, the daemon challenges: a normal user who has not
        /// unlocked. A gate that says yes clears it.
        locked: Arc<AtomicBool>,
        /// Whether listing is challenged too while locked. The daemon lets
        /// anybody list today.
        listing_needs_unlock: bool,
    }

    impl FakeProfileSource {
        fn new(profiles: Vec<ProfileInfo>) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                profiles,
                fail_with_transport: false,
                locked: Arc::new(AtomicBool::new(false)),
                listing_needs_unlock: false,
            }
        }

        /// The daemon as a normal user meets it.
        fn locked(profiles: Vec<ProfileInfo>) -> Self {
            let source = Self::new(profiles);
            source.locked.store(true, Ordering::SeqCst);
            source
        }

        /// The password dialog, answered as `answer` says. It writes into
        /// this source's call log.
        fn gate(&self, answer: Result<(), UnlockFailure>) -> FakeGate {
            FakeGate {
                calls: Arc::clone(&self.calls),
                locked: Arc::clone(&self.locked),
                answer,
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn challenge(&self) -> ProfileSourceError {
            ProfileSourceError::Challenge("org.namtor.Error.Challenge: org.namtor.manage".into())
        }
    }

    impl ProfileSource for FakeProfileSource {
        fn list_profiles(&self) -> Result<Vec<ProfileInfo>, ProfileSourceError> {
            self.calls.lock().unwrap().push("list_profiles".into());
            if self.fail_with_transport {
                Err(ProfileSourceError::Transport("bus unreachable".into()))
            } else if self.listing_needs_unlock && self.locked.load(Ordering::SeqCst) {
                Err(self.challenge())
            } else {
                Ok(self.profiles.clone())
            }
        }

        fn delete_profile(&self, uid: u32, profile_id: &str) -> Result<(), ProfileSourceError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete_profile:{uid}:{profile_id}"));
            if self.fail_with_transport {
                Err(ProfileSourceError::Transport("bus unreachable".into()))
            } else if self.locked.load(Ordering::SeqCst) {
                Err(self.challenge())
            } else {
                Ok(())
            }
        }
    }

    // --- issue #50: without sudo ---------------------------------------------

    const NO_AGENT: &str = "no authentication agent is running in this session";

    /// `namtor-cli remove` as a normal user: the daemon challenges, the
    /// command unlocks once (the desktop shows the password dialog), and the
    /// profile is removed.
    #[test]
    fn remove_without_sudo_unlocks_once_and_then_removes() {
        let daemon = FakeProfileSource::locked(vec![profile("default", "Alice", true)]);
        let gate = daemon.gate(Ok(()));
        let calls = Arc::clone(&daemon.calls);

        let exit = run_remove_daemon(&Unlocking::new(daemon, gate), 1000, "default");

        assert_eq!(exit, ExitCode::SUCCESS);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "delete_profile:1000:default",
                "unlock",
                "delete_profile:1000:default"
            ],
            "challenged, unlocked once, tried again"
        );
    }

    /// With sudo nothing changes: root is not challenged, so nobody is asked
    /// for anything.
    #[test]
    fn remove_with_sudo_asks_for_no_unlock() {
        let daemon = FakeProfileSource::new(vec![]);
        let gate = daemon.gate(Ok(()));
        let calls = Arc::clone(&daemon.calls);

        let exit = run_remove_daemon(&Unlocking::new(daemon, gate), 1000, "default");

        assert_eq!(exit, ExitCode::SUCCESS);
        assert_eq!(*calls.lock().unwrap(), ["delete_profile:1000:default"]);
    }

    /// The dialog was refused, or there was nobody to show one (a plain
    /// terminal, ssh): the command fails, does not try again, and says in
    /// one line what to do. It used to print the D-Bus error as it came.
    #[test]
    fn remove_that_cannot_unlock_fails_with_one_line_that_says_what_to_do() {
        for why in [
            UnlockFailure::Refused,
            UnlockFailure::Unavailable(NO_AGENT.into()),
        ] {
            let daemon = FakeProfileSource::locked(vec![]);
            let gate = daemon.gate(Err(why.clone()));
            let calls = Arc::clone(&daemon.calls);
            let source = Unlocking::new(daemon, gate);

            let exit = run_remove_daemon(&source, 1000, "default");

            assert_eq!(exit, ExitCode::FAILURE, "{why:?}");
            assert_eq!(
                *calls.lock().unwrap(),
                ["delete_profile:1000:default", "unlock"],
                "{why:?}: one unlock, and no second try"
            );

            let err = source
                .delete_profile(1000, "default")
                .expect_err("still locked");
            assert_eq!(err, ProfileSourceError::Locked(why.clone()));
            let line = failure_line("remove", &err);
            assert!(line.starts_with("remove: "), "{line}");
            assert!(!line.contains('\n'), "one line: {line:?}");
            assert!(line.contains("sudo"), "{line}");
            assert!(line.contains("settings app"), "{line}");
            assert!(
                !line.contains("org.namtor.Error"),
                "a D-Bus error name is not advice: {line}"
            );
        }
        // The daemon's reason is on the line where it gave one.
        let line = failure_line(
            "remove",
            &ProfileSourceError::Locked(UnlockFailure::Unavailable(NO_AGENT.into())),
        );
        assert!(line.contains(NO_AGENT), "{line}");
    }

    /// A challenge that reaches a command with nothing in front of it to
    /// unlock still does not print the raw error.
    #[test]
    fn a_challenge_nobody_unlocked_for_still_says_what_to_do() {
        let daemon = FakeProfileSource::locked(vec![]);
        let err = daemon.delete_profile(1000, "default").expect_err("locked");
        let line = failure_line("remove", &err);
        assert!(
            line.contains("sudo") && line.contains("settings app"),
            "{line}"
        );
        assert!(!line.contains("org.namtor.Error"), "{line}");
        assert_eq!(
            run_remove_daemon(&daemon, 1000, "default"),
            ExitCode::FAILURE
        );
    }

    /// Listing goes through the same helper. The daemon lets anybody list
    /// today, so nothing is asked; if it ever challenged, the command would
    /// unlock as the others do.
    #[test]
    fn list_goes_the_same_way_and_asks_only_when_challenged() {
        let daemon = FakeProfileSource::locked(vec![profile("default", "Alice", true)]);
        let gate = daemon.gate(Ok(()));
        let calls = Arc::clone(&daemon.calls);
        assert_eq!(
            run_list_daemon(&Unlocking::new(daemon, gate)),
            ExitCode::SUCCESS
        );
        assert_eq!(
            *calls.lock().unwrap(),
            ["list_profiles"],
            "no dialog to list"
        );

        let daemon = FakeProfileSource {
            listing_needs_unlock: true,
            ..FakeProfileSource::locked(vec![])
        };
        let gate = daemon.gate(Ok(()));
        let calls = Arc::clone(&daemon.calls);
        assert_eq!(
            run_list_daemon(&Unlocking::new(daemon, gate)),
            ExitCode::SUCCESS
        );
        assert_eq!(
            *calls.lock().unwrap(),
            ["list_profiles", "unlock", "list_profiles"]
        );
    }

    /// A failure that is no challenge is not answered with a password
    /// dialog.
    #[test]
    fn a_daemon_that_is_unreachable_is_not_asked_to_unlock() {
        let daemon = FakeProfileSource {
            fail_with_transport: true,
            ..FakeProfileSource::locked(vec![])
        };
        let gate = daemon.gate(Ok(()));
        let calls = Arc::clone(&daemon.calls);

        let exit = run_remove_daemon(&Unlocking::new(daemon, gate), 1000, "default");

        assert_eq!(exit, ExitCode::FAILURE);
        assert_eq!(*calls.lock().unwrap(), ["delete_profile:1000:default"]);
    }

    /// The daemon's challenge is recognised by its name on the wire, and
    /// nothing else is taken for it.
    #[test]
    fn the_daemons_challenge_is_classified_as_one() {
        use crate::unlock::method_error;

        let challenge = classify_dbus_error(method_error(
            "org.namtor.Error.Challenge",
            "org.namtor.manage",
        ));
        assert!(challenge.is_challenge(), "{challenge:?}");

        let refused =
            classify_dbus_error(method_error("org.namtor.Error.Denied", "org.namtor.manage"));
        assert!(
            matches!(refused, ProfileSourceError::Daemon(_)),
            "{refused:?}"
        );
    }

    fn profile(id: &str, name: &str, enabled: bool) -> ProfileInfo {
        ProfileInfo {
            id: id.into(),
            name: name.into(),
            enabled,
            created: 1000,
            last_used: 2000,
        }
    }

    #[test]
    fn list_daemon_calls_dbus_method_and_renders_profiles() {
        let svc = FakeProfileSource::new(vec![
            profile("default", "Alice", true),
            profile("work", "Alice-Work", false),
        ]);
        let exit = run_list_daemon(&svc);
        assert_eq!(exit, ExitCode::SUCCESS);
        let calls = svc.calls();
        assert!(calls.contains(&"list_profiles".to_string()));
    }

    #[test]
    fn list_daemon_renders_empty_profile_list() {
        let svc = FakeProfileSource::new(vec![]);
        let exit = run_list_daemon(&svc);
        assert_eq!(exit, ExitCode::SUCCESS);
    }

    #[test]
    fn list_daemon_transport_error_returns_failure() {
        let svc = FakeProfileSource {
            fail_with_transport: true,
            ..FakeProfileSource::new(vec![])
        };
        let exit = run_list_daemon(&svc);
        assert_eq!(exit, ExitCode::FAILURE);
    }

    #[test]
    fn list_local_returns_failure_when_store_unopenable() {
        // Pointing at a path that cannot be opened (under a read-only dir)
        // exercises the error path. The happy path (open a real store and
        // list uids) is tested in namtor-store itself.
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        // Opening with a nonexistent path that can't be auto-created (under
        // a file, not a dir) → store open fails → FAILURE.
        let bogus = dir.path().join("not_a_dir");
        std::fs::write(&bogus, b"x").unwrap();
        let exit = run_list_local(&bogus, &key_path);
        assert_eq!(exit, ExitCode::FAILURE);
    }

    #[test]
    fn remove_daemon_calls_delete_profile_with_uid_and_id() {
        let svc = FakeProfileSource::new(vec![]);
        let exit = run_remove_daemon(&svc, 1000, "default");
        assert_eq!(exit, ExitCode::SUCCESS);
        let calls = svc.calls();
        assert!(
            calls.contains(&"delete_profile:1000:default".to_string()),
            "remove --daemon must call delete_profile with uid+id, got: {calls:?}"
        );
    }

    #[test]
    fn remove_daemon_transport_error_returns_failure() {
        let svc = FakeProfileSource {
            fail_with_transport: true,
            ..FakeProfileSource::new(vec![])
        };
        let exit = run_remove_daemon(&svc, 1000, "default");
        assert_eq!(exit, ExitCode::FAILURE);
    }

    #[test]
    fn remove_local_returns_failure_when_store_unopenable() {
        // Same SEC-3 caveat as list_local_returns_failure_when_store_unopenable:
        // the happy path is tested in namtor-store; here we exercise the error
        // path (unopenable store → FAILURE).
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key");
        let bogus = dir.path().join("not_a_dir");
        std::fs::write(&bogus, b"x").unwrap();
        let exit = run_remove_local(1000, &bogus, &key_path);
        assert_eq!(exit, ExitCode::FAILURE);
    }

    #[test]
    fn resolve_profile_id_defaults_to_default() {
        assert_eq!(resolve_profile_id(None), "default");
        assert_eq!(resolve_profile_id(Some("work")), "work");
    }

    #[test]
    fn render_profile_list_no_biometric_tokens() {
        let profiles = vec![profile("default", "Alice", true)];
        let rendered = render_profile_list(&profiles);
        for forbidden in ["embedding", "vector", "threshold", "template", "biometric"] {
            assert!(
                !rendered.to_lowercase().contains(forbidden),
                "rendered list leaked `{forbidden}`: {rendered}"
            );
        }
    }
}
