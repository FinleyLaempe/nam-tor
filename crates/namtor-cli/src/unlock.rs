// SPDX-License-Identifier: GPL-3.0-only
//! Unlocking the daemon from the command line (issue #50).
//!
//! Since 0.4.0 the daemon changes nothing for a caller that has not unlocked
//! it (`org.namtor.Access1.Unlock`): every such call is answered with
//! `org.namtor.Error.Challenge`. root needs no unlock, so `sudo namtor-cli …`
//! works as it always did. Run as a normal user the commands used to print
//! that error and stop.
//!
//! Now a command that is challenged unlocks once and tries again. The daemon
//! asks polkit; in a graphical session the desktop's agent shows the password
//! dialog. If that does not end in a yes — the dialog was refused, or there
//! was nobody to show one, as in a plain terminal or over ssh — the command
//! fails with one line that says what to do instead
//! ([`UnlockFailure::hint`]).
//!
//! Everything in the CLI that calls the daemon over D-Bus goes through
//! [`with_unlock`]: the profile list and removal and the start of an
//! enrollment through [`Unlocking`], the status query directly.

use std::fmt;

/// D-Bus name, object and interface of the daemon's unlock.
const BUS_NAME: &str = "org.namtor.Manager";
const OBJECT_PATH: &str = "/org/namtor/Manager";
const INTERFACE_ACCESS: &str = "org.namtor.Access1";

/// The daemon's answer to a caller that has to unlock first.
const ERROR_CHALLENGE: &str = "org.namtor.Error.Challenge";

/// What every hint ends in: the two ways that work without this command
/// being unlocked.
const ADVICE: &str = "run this command with sudo, or use the Nam-tor settings app";

/// Why the daemon could not be unlocked for a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlockFailure {
    /// Somebody decided, and the answer was no: a wrong password, a
    /// dismissed dialog, a polkit rule that refuses.
    Refused,
    /// Nobody could be asked: no polkit agent in the session, no polkit, or
    /// a dialog nobody answered in time. Carries the daemon's reason.
    Unavailable(String),
    /// The daemon would not ask because a request is already waiting for
    /// its dialog. Carries the daemon's account.
    Waiting(String),
    /// The daemon is older than this command and has no unlock.
    Outdated,
    /// The unlock was granted and the daemon challenged the command again.
    StillLocked,
    /// The unlock could not be asked for at all. Carries the error.
    Other(String),
}

impl UnlockFailure {
    /// The one line a command prints when it could not be unlocked: what
    /// happened, and that `sudo` or the settings app is the way.
    pub fn hint(&self) -> String {
        match self {
            Self::Refused => format!("administrator authentication was refused; {ADVICE}"),
            Self::Unavailable(reason) => {
                format!("no password dialog could be shown ({reason}); {ADVICE}")
            }
            Self::Waiting(detail) => format!(
                "another password request is still waiting for its answer ({detail}); \
                 answer it and try again, or {ADVICE}"
            ),
            // The settings app would meet the same old daemon, so it is
            // offered for after the restart.
            Self::Outdated => "the running daemon is older than this command and cannot be \
                               unlocked; run this command with sudo, or restart the daemon \
                               (sudo systemctl restart namtor-daemon) and use the Nam-tor \
                               settings app"
                .to_string(),
            Self::StillLocked => {
                format!("the daemon still asks for an administrator after the unlock; {ADVICE}")
            }
            Self::Other(detail) => {
                format!("the daemon could not be unlocked ({detail}); {ADVICE}")
            }
        }
    }
}

impl fmt::Display for UnlockFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hint())
    }
}

/// Something that can unlock the daemon for the connection a command uses.
/// Production is [`BusUnlock`]; tests count the calls.
pub trait Unlock {
    fn unlock(&self) -> Result<(), UnlockFailure>;
}

/// What [`with_unlock`] has to know about the error of a daemon call.
pub trait Lockable: Sized {
    /// Whether the daemon answered that the caller has to unlock first.
    fn is_challenge(&self) -> bool;
    /// The error of a command that could not be unlocked.
    fn locked(why: UnlockFailure) -> Self;
}

/// Make a call to the daemon; if it is challenged, unlock once and make it
/// again.
///
/// A call that is not challenged is made once and the gate is never touched,
/// which is the whole of what happens under `sudo`. A refused or impossible
/// unlock, and a call that is challenged again after a granted one, end in
/// [`Lockable::locked`], whose message is the hint; there is no second
/// dialog.
pub fn with_unlock<T, E: Lockable>(
    gate: &dyn Unlock,
    mut call: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    match call() {
        Err(e) if e.is_challenge() => {}
        answered => return answered,
    }
    gate.unlock().map_err(E::locked)?;
    call().map_err(|e| {
        if e.is_challenge() {
            E::locked(UnlockFailure::StillLocked)
        } else {
            e
        }
    })
}

/// Whether a D-Bus error is the daemon asking for the unlock.
pub fn is_challenge(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _) if name.as_str() == ERROR_CHALLENGE)
}

/// What the daemon said in a D-Bus error, without the error's name: the
/// name is for programs, and these words go to a terminal.
fn said(detail: &Option<String>) -> String {
    detail.clone().unwrap_or_default()
}

/// The daemon's unlock, on the bus connection a command makes its calls on.
/// The daemon knows a caller by its connection, so it has to be that one.
pub struct BusUnlock {
    conn: zbus::blocking::Connection,
}

impl BusUnlock {
    pub fn on(conn: &zbus::blocking::Connection) -> Self {
        Self { conn: conn.clone() }
    }

    /// What an error of the `Unlock` call means.
    fn classify(e: zbus::Error) -> UnlockFailure {
        let zbus::Error::MethodError(name, detail, _) = &e else {
            return UnlockFailure::Other(e.to_string());
        };
        match name.as_str() {
            "org.namtor.Error.Denied" => UnlockFailure::Refused,
            "org.namtor.Error.UnlockUnavailable" => UnlockFailure::Unavailable(said(detail)),
            "org.namtor.Error.State" => UnlockFailure::Waiting(said(detail)),
            "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownMethod" => UnlockFailure::Outdated,
            _ => UnlockFailure::Other(e.to_string()),
        }
    }
}

impl Unlock for BusUnlock {
    fn unlock(&self) -> Result<(), UnlockFailure> {
        self.conn
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE_ACCESS),
                "Unlock",
                &(),
            )
            .map(|_reply| ())
            .map_err(Self::classify)
    }
}

/// A source of daemon calls, with the unlock in front of the calls that may
/// need it. `list.rs` and `enroll_session.rs` say which those are for their
/// traits.
pub struct Unlocking<S, U> {
    pub(crate) inner: S,
    pub(crate) gate: U,
}

impl<S, U: Unlock> Unlocking<S, U> {
    pub fn new(inner: S, gate: U) -> Self {
        Self { inner, gate }
    }
}

// The helpers the tests of the commands share. A private module, re-exported
// to the crate below, because that is the shape the workspace's no-`expect`
// scan (`namtor-daemon/tests/g5_no_unwrap.rs`) reads as test code:
// `#[cfg(test)]` on one line, `mod … {` on the next.
#[cfg(test)]
mod testing {
    //! A gate that counts, for the tests of the commands.

    use super::{Unlock, UnlockFailure};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// An unlock that writes itself into the same log as the calls it
    /// unlocks, and that opens `locked` when it says yes.
    pub(crate) struct FakeGate {
        pub(crate) calls: Arc<Mutex<Vec<String>>>,
        pub(crate) locked: Arc<AtomicBool>,
        pub(crate) answer: Result<(), UnlockFailure>,
    }

    impl Unlock for FakeGate {
        fn unlock(&self) -> Result<(), UnlockFailure> {
            self.calls.lock().expect("call log").push("unlock".into());
            if self.answer.is_ok() {
                self.locked.store(false, Ordering::SeqCst);
            }
            self.answer.clone()
        }
    }

    /// A D-Bus error reply as zbus hands it to a caller.
    pub(crate) fn method_error(name: &str, detail: &str) -> zbus::Error {
        zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from(name.to_string()).expect("error name"),
            Some(detail.to_string()),
            zbus::message::Message::method_call("/org/namtor/Manager", "Ping")
                .expect("builder")
                .destination("org.namtor.Manager")
                .expect("destination")
                .interface("org.namtor.Manager")
                .expect("interface")
                .build(&())
                .expect("message"),
        )
    }
}

#[cfg(test)]
pub(crate) use testing::{method_error, FakeGate};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// The error of a call in these tests: the challenge, a refusal that is
    /// none, and what `with_unlock` makes of a failed unlock.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum CallError {
        Challenge,
        NotFound,
        Locked(UnlockFailure),
    }

    impl Lockable for CallError {
        fn is_challenge(&self) -> bool {
            matches!(self, Self::Challenge)
        }
        fn locked(why: UnlockFailure) -> Self {
            Self::Locked(why)
        }
    }

    struct Daemon {
        calls: Arc<Mutex<Vec<String>>>,
        locked: Arc<AtomicBool>,
    }

    impl Daemon {
        fn new(locked: bool) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                locked: Arc::new(AtomicBool::new(locked)),
            }
        }

        fn gate(&self, answer: Result<(), UnlockFailure>) -> FakeGate {
            FakeGate {
                calls: Arc::clone(&self.calls),
                locked: Arc::clone(&self.locked),
                answer,
            }
        }

        /// A call that changes something: challenged while locked.
        fn change(&self) -> Result<&'static str, CallError> {
            self.calls.lock().unwrap().push("change".into());
            if self.locked.load(Ordering::SeqCst) {
                Err(CallError::Challenge)
            } else {
                Ok("done")
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    /// As root, or for a call that needs no unlock: one call, and nobody is
    /// asked for a password.
    #[test]
    fn a_call_that_is_not_challenged_is_made_once_and_asks_nobody() {
        let daemon = Daemon::new(false);
        let gate = daemon.gate(Ok(()));

        assert_eq!(with_unlock(&gate, || daemon.change()), Ok("done"));

        assert_eq!(daemon.calls(), ["change"]);
    }

    /// As a normal user: challenged, unlocked once, made again.
    #[test]
    fn a_challenged_call_unlocks_once_and_is_made_again() {
        let daemon = Daemon::new(true);
        let gate = daemon.gate(Ok(()));

        assert_eq!(with_unlock(&gate, || daemon.change()), Ok("done"));

        assert_eq!(daemon.calls(), ["change", "unlock", "change"]);
    }

    /// The unlock did not end in a yes: the call is not made again, and the
    /// error is the reason, whatever it was.
    #[test]
    fn a_failed_unlock_ends_the_call_with_its_reason() {
        for why in [
            UnlockFailure::Refused,
            UnlockFailure::Unavailable("no authentication agent is running in this session".into()),
            UnlockFailure::Waiting("too many unlock requests are waiting".into()),
            UnlockFailure::Outdated,
            UnlockFailure::Other("the bus went away".into()),
        ] {
            let daemon = Daemon::new(true);
            let gate = daemon.gate(Err(why.clone()));

            assert_eq!(
                with_unlock(&gate, || daemon.change()),
                Err(CallError::Locked(why))
            );

            assert_eq!(daemon.calls(), ["change", "unlock"], "no second try");
        }
    }

    /// A yes that the daemon then does not honour is not asked for again:
    /// one dialog a command, at most.
    #[test]
    fn a_call_challenged_again_after_the_unlock_gives_up() {
        let daemon = Daemon::new(true);
        // Says yes and opens nothing.
        let gate = FakeGate {
            calls: Arc::clone(&daemon.calls),
            locked: Arc::new(AtomicBool::new(true)),
            answer: Ok(()),
        };

        assert_eq!(
            with_unlock(&gate, || daemon.change()),
            Err(CallError::Locked(UnlockFailure::StillLocked))
        );

        assert_eq!(daemon.calls(), ["change", "unlock", "change"]);
    }

    /// Any other failure is the call's own and is passed on as it is,
    /// before the unlock and after it.
    #[test]
    fn other_failures_are_passed_on_untouched() {
        let daemon = Daemon::new(false);
        let gate = daemon.gate(Ok(()));
        let failing = || -> Result<(), CallError> {
            daemon.calls.lock().unwrap().push("change".into());
            Err(CallError::NotFound)
        };
        assert_eq!(with_unlock(&gate, failing), Err(CallError::NotFound));
        assert_eq!(daemon.calls(), ["change"], "nobody is asked for a password");

        let daemon = Daemon::new(true);
        let gate = daemon.gate(Ok(()));
        let failing_after = || -> Result<(), CallError> {
            daemon.change()?;
            Err(CallError::NotFound)
        };
        assert_eq!(with_unlock(&gate, failing_after), Err(CallError::NotFound));
        assert_eq!(daemon.calls(), ["change", "unlock", "change"]);
    }

    /// Every hint is one line, and says the two things that work.
    #[test]
    fn every_hint_is_one_line_that_names_sudo_and_the_settings_app() {
        for why in [
            UnlockFailure::Refused,
            UnlockFailure::Unavailable("no authentication agent is running in this session".into()),
            UnlockFailure::Waiting(
                "an unlock request of this connection is already waiting for its answer".into(),
            ),
            UnlockFailure::Outdated,
            UnlockFailure::StillLocked,
            UnlockFailure::Other("I/O error".into()),
        ] {
            let hint = why.hint();
            assert!(!hint.contains('\n'), "{why:?}: more than one line: {hint}");
            assert!(hint.contains("sudo"), "{why:?}: {hint}");
            assert!(hint.contains("settings app"), "{why:?}: {hint}");
            assert!(
                !hint.contains("org.namtor.Error"),
                "{why:?}: a D-Bus error name is not advice: {hint}"
            );
            assert_eq!(why.to_string(), hint);
        }
        // The daemon's reason is kept where it gave one.
        assert!(
            UnlockFailure::Unavailable("polkit could not be asked".into())
                .hint()
                .contains("polkit could not be asked")
        );
    }

    /// The daemon's answers to `Unlock`, by their names on the wire.
    #[test]
    fn the_answers_to_an_unlock_are_told_apart() {
        let classify = |name: &str, detail: &str| BusUnlock::classify(method_error(name, detail));

        assert_eq!(
            classify("org.namtor.Error.Denied", "org.namtor.manage"),
            UnlockFailure::Refused
        );
        assert_eq!(
            classify(
                "org.namtor.Error.UnlockUnavailable",
                "no authentication agent is running in this session"
            ),
            UnlockFailure::Unavailable("no authentication agent is running in this session".into())
        );
        assert_eq!(
            classify(
                "org.namtor.Error.State",
                "too many unlock requests are waiting for their answer"
            ),
            UnlockFailure::Waiting("too many unlock requests are waiting for their answer".into())
        );
        for missing in [
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnknownMethod",
        ] {
            assert_eq!(
                classify(missing, "Unknown interface 'org.namtor.Access1'"),
                UnlockFailure::Outdated
            );
        }
        assert!(matches!(
            classify("org.freedesktop.DBus.Error.NoReply", "gone"),
            UnlockFailure::Other(_)
        ));
    }

    #[test]
    fn only_the_daemons_challenge_is_a_challenge() {
        assert!(is_challenge(&method_error(
            "org.namtor.Error.Challenge",
            "org.namtor.manage"
        )));
        assert!(!is_challenge(&method_error(
            "org.namtor.Error.Denied",
            "org.namtor.manage"
        )));
        assert!(!is_challenge(&zbus::Error::Failure("challenge".into())));
    }
}
