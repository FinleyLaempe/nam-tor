// SPDX-License-Identifier: GPL-3.0-only
//! Who may change things, against a server that answers exactly as polkitd
//! does (issue #43).
//!
//! The rule: a caller unlocks once, and the daemon remembers that for as long
//! as the caller's connection lives. Unlocking is the one place polkit is
//! asked, with user interaction allowed, so that the session's agent can put
//! up the password dialog. Everything else is answered from memory — no
//! polkit round trip per method call, and no dialog a background poll could
//! raise. root needs no unlock; a socket peer (the PAM module) never gets
//! one.
//!
//! `CheckAuthorization` takes a `(sa{sv})` subject and returns a single
//! `(bba{ss})` struct. A mismatch in either direction makes the unlock fall
//! into its deserialise-error arm and refuse everybody, with nothing in the
//! journal to distinguish it from a polkit rule that says no — hence a real
//! exchange over a socket rather than a mock of the trait.
//!
//! What polkit answers also decides what the caller is told (issue #58): a
//! user who said no and a session with nobody to ask are different things,
//! and they arrive in the same struct.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use namtor_daemon::dbus::{
    action, AuthzDecision, NobodyToAsk, PeerIdentity, PolkitAuthority, UnlockAnswer,
};
use namtor_daemon::manager::polkit::SystemPolkit;
use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedValue, Type};

/// polkit's `AuthorizationResult`: one struct, `(bba{ss})`.
#[derive(Debug, Serialize, Deserialize, Type)]
struct AuthorizationResult {
    is_authorized: bool,
    is_challenge: bool,
    details: HashMap<String, String>,
}

/// What the fake authority should answer.
#[derive(Clone, Copy)]
enum Answer {
    /// The user typed an administrator's password.
    Authorized,
    /// polkit would have asked, and found no agent to put up the dialog:
    /// the challenge comes back unanswered.
    Challenge,
    /// The user failed to authenticate, or a rule says no.
    Denied,
    /// The user closed the dialog.
    Dismissed,
    /// polkit could not answer the question at all: the action is not
    /// installed, the daemon does not own it, …
    Failed,
    /// The check was cancelled while it waited.
    Cancelled,
    /// Nobody answers the dialog for this long.
    Silent(Duration),
}

/// polkit's own errors, as far as these tests raise them.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    Cancelled(String),
}

struct FakeAuthority {
    answer: Answer,
    seen: Seen,
    cancelled: Cancelled,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl FakeAuthority {
    #[zbus(name = "CheckAuthorization")]
    fn check_authorization(
        &self,
        subject: (String, HashMap<String, OwnedValue>),
        action_id: String,
        _details: HashMap<String, String>,
        flags: u32,
        _cancellation_id: String,
    ) -> Result<AuthorizationResult, PolkitError> {
        let (kind, props) = subject;
        let name = props
            .get("name")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default();
        self.seen
            .lock()
            .expect("seen poisoned")
            .push((format!("{kind}:{name}"), action_id, flags));
        let mut details = HashMap::new();
        let (is_authorized, is_challenge) = match self.answer {
            Answer::Authorized => (true, false),
            Answer::Challenge => (false, true),
            Answer::Denied => (false, false),
            Answer::Dismissed => {
                details.insert("polkit.dismissed".to_string(), "true".to_string());
                (false, false)
            }
            Answer::Failed => {
                return Err(PolkitError::Failed(
                    "Action org.namtor.manage is not registered".into(),
                ))
            }
            Answer::Cancelled => return Err(PolkitError::Cancelled("cancelled".into())),
            Answer::Silent(for_how_long) => {
                std::thread::sleep(for_how_long);
                (false, false)
            }
        };
        Ok(AuthorizationResult {
            is_authorized,
            is_challenge,
            details,
        })
    }

    #[zbus(name = "CancelCheckAuthorization")]
    fn cancel_check_authorization(&self, cancellation_id: String) {
        self.cancelled
            .lock()
            .expect("cancelled poisoned")
            .push(cancellation_id);
    }
}

/// Every `CheckAuthorization` the fake received: subject, action id, flags.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, String, u32)>>>;

/// Every cancellation id the fake was asked to cancel.
type Cancelled = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A fake authority and the daemon's side of it.
struct Polkit {
    pk: SystemPolkit,
    seen: Seen,
    cancelled: Cancelled,
    /// Kept so that the fake stays up for the life of the test; dropped to
    /// take polkit away.
    server: Option<zbus::Connection>,
}

impl Polkit {
    /// Ask and, on a yes, remember: what the daemon does for a caller that
    /// is still on the bus when the answer arrives.
    fn unlock(&self, peer: &PeerIdentity, bus_name: &str) -> UnlockAnswer {
        let answer = self.pk.ask_unlock(peer, "namtor-unlock-test");
        if answer == UnlockAnswer::Granted {
            self.pk.remember(bus_name);
        }
        answer
    }

    fn cancelled(&self) -> Vec<String> {
        self.cancelled.lock().expect("cancelled").clone()
    }

    /// Wait until the fake has been asked to cancel `id`.
    fn wait_for_cancel(&self, id: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.cancelled().iter().any(|c| c == id) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

/// polkit's `CheckAuthorizationFlags.AllowUserInteraction`.
const ALLOW_USER_INTERACTION: u32 = 1;

/// Everything a caller can ask to do.
const OPERATIONS: [&str; 5] = [
    action::ENROLL_SELF,
    action::ENROLL_OTHER,
    action::DELETE,
    action::CONFIGURE,
    action::CONFIGURE_PAM,
];

/// A `SystemPolkit` wired to a fake authority on a private p2p pair, plus the
/// record of what that authority received. The server connection is returned
/// so it stays alive for the life of the test.
fn authority(answer: Answer) -> (SystemPolkit, Seen, zbus::Connection) {
    let mut polkit = polkit(answer, None);
    let server = polkit.server.take().expect("just built");
    (polkit.pk, polkit.seen, server)
}

/// As [`authority`], with what the fake was asked to cancel, and with the
/// daemon giving up on an answer after `method_timeout` if one is given.
fn polkit(answer: Answer, method_timeout: Option<Duration>) -> Polkit {
    let (a, b) = UnixStream::pair().expect("socketpair");
    let guid = zbus::Guid::generate();
    let seen: Seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cancelled = Cancelled::default();

    let seen_server = std::sync::Arc::clone(&seen);
    let cancelled_server = std::sync::Arc::clone(&cancelled);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("fake_polkit".into())
        .spawn(move || {
            let result = zbus::block_on(async {
                zbus::connection::Builder::unix_stream(a)
                    .server(guid)
                    .map_err(|e| zbus::Error::Failure(e.to_string()))?
                    .p2p()
                    .serve_at(
                        "/org/freedesktop/PolicyKit1/Authority",
                        FakeAuthority {
                            answer,
                            seen: seen_server,
                            cancelled: cancelled_server,
                        },
                    )?
                    .build()
                    .await
            });
            let _ = tx.send(result);
        })
        .expect("spawn fake polkit");

    let mut client = zbus::blocking::connection::Builder::unix_stream(b).p2p();
    if let Some(timeout) = method_timeout {
        client = client.method_timeout(timeout);
    }
    let client = client.build().expect("client connection");
    let server = rx.recv().expect("server channel").expect("server built");
    Polkit {
        pk: SystemPolkit::with_connection(client),
        seen,
        cancelled,
        server: Some(server),
    }
}

/// Ask and, on a yes, remember, for the caller [`peer`] makes.
fn unlock(pk: &SystemPolkit) -> UnlockAnswer {
    let answer = pk.ask_unlock(&peer(), "namtor-unlock-test");
    if answer == UnlockAnswer::Granted {
        pk.remember(PEER_BUS_NAME);
    }
    answer
}

const PEER_BUS_NAME: &str = ":1.42";

fn peer() -> PeerIdentity {
    PeerIdentity::from_bus(
        1000,
        4242,
        "namtor-enroll-wizard".into(),
        PEER_BUS_NAME.into(),
    )
}

fn asked(seen: &Seen) -> usize {
    seen.lock().expect("seen").len()
}

/// The fake is only worth anything if it answers in polkit's shape. polkit's
/// `AuthorizationResult` is documented as `(bba{ss})`; if this fake drifted
/// to three separate out-arguments, the tests below would pass against a
/// reply the real authority never sends.
#[test]
fn the_fake_answers_in_polkits_shape() {
    assert_eq!(AuthorizationResult::SIGNATURE.to_string(), "(bba{ss})");
}

/// And the subject goes out in polkit's shape too.
#[test]
fn the_subject_is_sent_in_polkits_shape() {
    type Subject = (String, HashMap<String, OwnedValue>);
    assert_eq!(Subject::SIGNATURE.to_string(), "(sa{sv})");
}

/// Until it has unlocked, a caller may change nothing — its own face profile
/// included: adding a face to an account adds a way into it. The answer is
/// `Challenge`, which tells the client that unlocking is what is missing, and
/// polkit is not asked: a method call must never be what raises a dialog.
#[test]
fn a_caller_that_has_not_unlocked_is_challenged_and_polkit_is_not_asked() {
    let (pk, seen, _server) = authority(Answer::Authorized);
    for op in OPERATIONS {
        assert_eq!(
            pk.check(op, &peer(), 1000),
            AuthzDecision::Challenge,
            "{op}"
        );
    }
    assert_eq!(asked(&seen), 0);
}

/// Unlocking asks polkit about the caller, for the one action the package
/// declares, and lets the agent interact with the user.
#[test]
fn unlocking_asks_polkit_once_and_allows_the_password_dialog() {
    let (pk, seen, _server) = authority(Answer::Authorized);
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    assert_eq!(
        *seen.lock().expect("seen"),
        [(
            "system-bus-name::1.42".to_string(),
            action::MANAGE.to_string(),
            ALLOW_USER_INTERACTION
        )],
        "the subject, action and flags must arrive as polkit expects them"
    );
}

/// Asking is not unlocking. The daemon first makes sure the caller is still
/// on the bus, and only then remembers the yes.
#[test]
fn a_yes_is_not_remembered_until_the_daemon_says_so() {
    let (pk, _seen, _server) = authority(Answer::Authorized);
    assert_eq!(
        pk.ask_unlock(&peer(), "namtor-unlock-test"),
        UnlockAnswer::Granted
    );
    assert_eq!(
        pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Challenge,
        "asked, and not yet remembered"
    );
    pk.remember(PEER_BUS_NAME);
    assert_eq!(
        pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Allowed
    );
}

/// The point of it: one password, then no more questions for as long as the
/// caller stays connected.
#[test]
fn an_unlocked_caller_may_do_everything_without_polkit_being_asked_again() {
    let (pk, seen, _server) = authority(Answer::Authorized);
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    for _ in 0..3 {
        for op in OPERATIONS {
            assert_eq!(pk.check(op, &peer(), 999), AuthzDecision::Allowed, "{op}");
        }
    }
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    assert_eq!(asked(&seen), 1, "one question for the whole connection");
}

/// A wrong password, a dismissed dialog, a rule that says no: somebody
/// decided, the answer is a refusal, and the caller stays locked.
#[test]
fn a_refused_unlock_leaves_the_caller_locked() {
    for answer in [Answer::Denied, Answer::Dismissed] {
        let (pk, _seen, _server) = authority(answer);
        assert_eq!(unlock(&pk), UnlockAnswer::Refused);
        assert_eq!(
            pk.check(action::DELETE, &peer(), 1000),
            AuthzDecision::Challenge
        );
    }
}

/// A session with no polkit agent cannot put up the dialog. polkit hands the
/// challenge back unanswered, and that is not the user refusing: there was
/// nobody to ask. It used to be reported as `Denied`, and the settings app
/// told the user to enter a password into a dialog that never came.
#[test]
fn a_session_without_an_agent_is_nobody_to_ask_and_not_a_refusal() {
    let (pk, _seen, _server) = authority(Answer::Challenge);
    assert_eq!(unlock(&pk), UnlockAnswer::Unavailable(NobodyToAsk::NoAgent));
    assert_eq!(
        pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Challenge,
        "and the caller stays locked"
    );
}

/// An error from polkit is not an answer from the user either: the action is
/// not installed, the daemon is not its owner, polkit is not what it says.
#[test]
fn an_error_from_polkit_is_nobody_to_ask_and_not_a_refusal() {
    let polkit = polkit(Answer::Failed, None);
    assert_eq!(
        polkit.unlock(&peer(), PEER_BUS_NAME),
        UnlockAnswer::Unavailable(NobodyToAsk::NoPolkit)
    );
    assert_eq!(
        polkit.pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Challenge
    );
}

/// And so is polkit having gone away.
#[test]
fn a_polkit_that_is_gone_is_nobody_to_ask() {
    let mut polkit = polkit(Answer::Authorized, None);
    drop(polkit.server.take());
    assert_eq!(
        polkit.unlock(&peer(), PEER_BUS_NAME),
        UnlockAnswer::Unavailable(NobodyToAsk::NoPolkit)
    );
}

/// A dialog nobody answers is given up on, said to have timed out, and
/// taken down: the question is cancelled under the name it was asked with.
#[test]
fn a_dialog_nobody_answers_times_out_and_is_cancelled() {
    let polkit = polkit(
        Answer::Silent(Duration::from_millis(1500)),
        Some(Duration::from_millis(200)),
    );

    let asked_at = Instant::now();
    let answer = polkit.pk.ask_unlock(&peer(), "namtor-unlock-77");

    assert_eq!(answer, UnlockAnswer::Unavailable(NobodyToAsk::TimedOut));
    assert!(
        asked_at.elapsed() < Duration::from_millis(1200),
        "gave up after {:?}, which is the dialog's time and not the daemon's",
        asked_at.elapsed()
    );
    assert!(
        polkit.wait_for_cancel("namtor-unlock-77"),
        "the dialog was left up: {:?}",
        polkit.cancelled()
    );
}

/// Withdrawing a question names it and does not wait for polkit: whoever
/// withdraws is the thread that notices clients leaving, and polkit may be
/// busy with the very dialog that is to go.
#[test]
fn withdrawing_a_question_names_it_and_does_not_wait_for_polkit() {
    // The fake is inside a `CheckAuthorization` for the next second and a
    // half, and reads nothing else meanwhile.
    let polkit = polkit(
        Answer::Silent(Duration::from_millis(1500)),
        Some(Duration::from_secs(10)),
    );
    let asking = {
        let pk = polkit.pk.clone();
        std::thread::spawn(move || pk.ask_unlock(&peer(), "namtor-unlock-78"))
    };
    while asked(&polkit.seen) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }

    let withdrawn_at = Instant::now();
    polkit.pk.cancel_unlock("namtor-unlock-78");
    let took = withdrawn_at.elapsed();

    assert!(
        took < Duration::from_millis(500),
        "withdrawing waited {took:?} for a polkit that was busy"
    );
    assert!(
        polkit.wait_for_cancel("namtor-unlock-78"),
        "polkit was not told: {:?}",
        polkit.cancelled()
    );
    let _ = asking.join();
}

/// A check that polkit ends because it was cancelled was withdrawn by the
/// daemon itself. It is not cancelled a second time.
#[test]
fn a_check_polkit_cancelled_is_reported_as_withdrawn() {
    let polkit = polkit(Answer::Cancelled, None);

    let answer = polkit.pk.ask_unlock(&peer(), "namtor-unlock-79");

    assert_eq!(answer, UnlockAnswer::Unavailable(NobodyToAsk::Withdrawn));
    std::thread::sleep(Duration::from_millis(200));
    assert!(polkit.cancelled().is_empty(), "{:?}", polkit.cancelled());
}

/// The unlock belongs to one connection. Another program of the same user
/// does not inherit it.
#[test]
fn the_unlock_does_not_extend_to_another_connection_of_the_same_user() {
    let (pk, _seen, _server) = authority(Answer::Authorized);
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    let other = PeerIdentity::from_bus(1000, 4343, "something-else".into(), ":1.43".into());
    assert_eq!(
        pk.check(action::DELETE, &other, 1000),
        AuthzDecision::Challenge
    );
}

/// When the caller leaves the bus the unlock is gone.
#[test]
fn a_caller_that_left_the_bus_is_forgotten() {
    let (pk, _seen, _server) = authority(Answer::Authorized);
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    pk.forget(":1.42");
    assert_eq!(
        pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Challenge
    );
}

/// The daemon's services each hold their own handle on the authority. An
/// unlock through one has to count for all of them.
#[test]
fn every_handle_on_the_authority_sees_the_same_unlocks() {
    let (pk, _seen, _server) = authority(Answer::Authorized);
    let another_handle = pk.clone();
    assert_eq!(unlock(&pk), UnlockAnswer::Granted);
    assert_eq!(
        another_handle.check(action::CONFIGURE_PAM, &peer(), 0),
        AuthzDecision::Allowed
    );
    another_handle.forget(":1.42");
    assert_eq!(
        pk.check(action::CONFIGURE_PAM, &peer(), 0),
        AuthzDecision::Challenge
    );
}

/// `sudo namtor-cli …`: root can already do anything to this machine, so it
/// is not asked to prove it, and polkit is not consulted.
#[test]
fn root_needs_no_unlock() {
    let (pk, seen, _server) = authority(Answer::Denied);
    let root = PeerIdentity::from_bus(0, 77, "namtor-cli".into(), ":1.7".into());
    for op in OPERATIONS {
        assert_eq!(pk.check(op, &root, 1000), AuthzDecision::Allowed, "{op}");
    }
    assert_eq!(
        pk.ask_unlock(&root, "namtor-unlock-test"),
        UnlockAnswer::Granted
    );
    assert_eq!(asked(&seen), 0);
}

/// A peer with no bus name is a socket peer — the PAM module — and must never
/// be allowed to manage anything, nor reach polkit, whatever uid it has.
#[test]
fn a_peer_without_a_bus_name_is_refused_and_never_reaches_polkit() {
    let (pk, seen, _server) = authority(Answer::Authorized);
    let socket_peer = PeerIdentity::from_bus(0, 1, "pam_namtor".into(), String::new());
    assert_eq!(
        pk.check(action::DELETE, &socket_peer, 0),
        AuthzDecision::Denied
    );
    assert_eq!(
        pk.ask_unlock(&socket_peer, "namtor-unlock-test"),
        UnlockAnswer::Refused
    );
    assert_eq!(asked(&seen), 0, "a socket peer must not be asked about");
}

/// With no polkit to ask, nobody can unlock — and root still needs none.
#[test]
fn without_polkit_only_root_gets_in() {
    let pk = SystemPolkit::for_testing();
    assert_eq!(
        unlock(&pk),
        UnlockAnswer::Unavailable(NobodyToAsk::NoPolkit)
    );
    assert_eq!(
        pk.check(action::DELETE, &peer(), 1000),
        AuthzDecision::Challenge
    );
    let root = PeerIdentity::from_bus(0, 77, "namtor-cli".into(), ":1.7".into());
    assert_eq!(
        pk.check(action::DELETE, &root, 1000),
        AuthzDecision::Allowed
    );
}
