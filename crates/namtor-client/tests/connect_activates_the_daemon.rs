// SPDX-License-Identifier: GPL-3.0-only
//! Connecting must start a daemon that is installed but not running, and
//! unlocking, the enrollment preview and the recognition test must reach it.
//!
//! The packages ship the daemon on demand: its systemd unit is not enabled,
//! and the bus starts it when a message is addressed to `org.namtor.Manager`.
//! `connect()` used to ask the bus for the names that currently have an owner
//! and give up when the daemon's was not among them — so it never addressed
//! the daemon, the bus was never asked to start it, and after an install or a
//! reboot the settings app reported the daemon unreachable until something
//! else happened to start it.
//!
//! No fake can show that: whether a call starts the daemon is decided by the
//! message bus. These tests run a private `dbus-daemon` whose service
//! directory makes `org.namtor.Manager` activatable, and drive the same
//! handshake `connect()` runs against it. The activated "daemon" is this test
//! binary re-executed (see [`stand_in_daemon`]).
//!
//! `dbus-daemon` is the reference bus; production hosts mostly run
//! dbus-broker, which starts services the same way but words its failures
//! differently. The failure names of both are pinned by the unit tests next
//! to the mapping in `dbus_client.rs`.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use namtor_client::dbus_client::DbusManagerClient;
use namtor_client::types::{
    LivenessCheck, ManagerError, PreviewFrame, RecognitionReport, RecognitionVerdict, SessionId,
    API_VERSION_V3,
};
use namtor_client::ManagerClient;

const BUS_NAME: &str = "org.namtor.Manager";

/// Tells the re-executed test binary which daemon to stand in for. Set on the
/// private bus, which hands its environment to everything it activates.
const ROLE_ENV: &str = "NAMTOR_TEST_STAND_IN_DAEMON";
/// CI sets this so a runner without `dbus-daemon` fails instead of skipping.
const REQUIRE_ENV: &str = "NAMTOR_REQUIRE_BUS_TESTS";

/// What the bus finds when it goes to start `org.namtor.Manager`.
#[derive(Clone, Copy)]
enum Installed {
    /// A daemon that comes up and speaks v3.
    Working,
    /// A daemon that exits before it takes its name.
    Broken,
    /// A daemon that comes up and refuses every unlock.
    Refusing,
    /// A daemon that comes up and can ask nobody: the session has no polkit
    /// agent.
    Agentless,
    /// A daemon whose caller already has an unlock waiting for its answer.
    AlreadyAsking,
    /// A daemon from before the recognition test: v3, and no `Test1`.
    Outdated,
    /// The released 0.3.9 daemon: v3 and nothing beside it — no `Access1`,
    /// no `Preview1`, no `Test1`.
    Release039,
    /// No service file: the package is not installed.
    Nothing,
}

impl Installed {
    fn role(self) -> Option<&'static str> {
        match self {
            Installed::Working => Some("working"),
            Installed::Broken => Some("broken"),
            Installed::Refusing => Some("refusing"),
            Installed::Agentless => Some("agentless"),
            Installed::AlreadyAsking => Some("already-asking"),
            Installed::Outdated => Some("outdated"),
            Installed::Release039 => Some("release-0.3.9"),
            Installed::Nothing => None,
        }
    }
}

/// A `dbus-daemon` nobody else is connected to, killed on drop.
struct PrivateBus {
    daemon: Child,
    address: String,
    log: PathBuf,
    _dir: tempfile::TempDir,
}

impl PrivateBus {
    /// `None` when `dbus-daemon` is not installed and the run does not
    /// insist on it.
    fn start(installed: Installed) -> Option<Self> {
        let dir = tempfile::tempdir().expect("tempdir");
        let services = dir.path().join("services");
        std::fs::create_dir(&services).expect("service dir");

        if installed.role().is_some() {
            let exe = std::env::current_exe().expect("test binary path");
            std::fs::write(
                services.join(format!("{BUS_NAME}.service")),
                format!(
                    "[D-BUS Service]\nName={BUS_NAME}\nExec={} --exact stand_in_daemon --nocapture\n",
                    exe.display()
                ),
            )
            .expect("service file");
        }

        let socket = dir.path().join("bus");
        let log = dir.path().join("bus.log");
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={socket}</listen>
  <servicedir>{services}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                socket = socket.display(),
                services = services.display(),
            ),
        )
        .expect("bus config");

        // Whatever the bus activates inherits these: the stand-in daemon is
        // a test binary and prints a test report, which belongs nowhere.
        let mut command = Command::new("dbus-daemon");
        command
            .arg(format!("--config-file={}", config.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("bus log"))
            .env_remove(ROLE_ENV);
        if let Some(role) = installed.role() {
            command.env(ROLE_ENV, role);
        }
        let mut daemon = match command.spawn() {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::env::var_os(REQUIRE_ENV).is_some() {
                    panic!("{REQUIRE_ENV} is set but dbus-daemon is not installed");
                }
                eprintln!("skip: dbus-daemon is not installed");
                return None;
            }
            Err(e) => panic!("spawn dbus-daemon: {e}"),
        };

        // Wait for the bus to listen rather than for some amount of time.
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            if let Some(status) = daemon.try_wait().expect("poll dbus-daemon") {
                panic!(
                    "dbus-daemon exited ({status}): {}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
            }
            assert!(Instant::now() < deadline, "dbus-daemon never listened");
            std::thread::sleep(Duration::from_millis(5));
        }

        Some(Self {
            daemon,
            address: format!("unix:path={}", socket.display()),
            log,
            _dir: dir,
        })
    }

    /// What the bus and the processes it started wrote to stderr.
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn connection(&self) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .expect("bus address")
            .build()
            .expect("connect to the private bus")
    }

    /// Whether a process currently owns the daemon's name.
    fn daemon_is_running(&self) -> bool {
        self.connection()
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &BUS_NAME,
            )
            .expect("NameHasOwner")
            .body()
            .deserialize()
            .expect("NameHasOwner body")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        // The stand-in daemon exits when its bus goes away.
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// The state every install and every boot leaves behind: the daemon can be
/// started, and nothing has started it. Connecting has to.
#[test]
fn connecting_starts_a_daemon_that_is_installed_but_not_running() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    assert!(
        !bus.daemon_is_running(),
        "precondition: nothing has started the daemon yet"
    );

    let connected = DbusManagerClient::connect_over(bus.connection());

    assert!(
        connected.is_ok(),
        "connecting must start the daemon, got {:?}\n{}",
        connected.err(),
        bus.log()
    );
    assert!(
        bus.daemon_is_running(),
        "the bus must have started the daemon"
    );
}

/// Issue #45: a connection this client makes itself has a limit on how long a
/// call waits. `connect()` is this with the system bus for a bus; only which
/// bus it is cannot be tried here.
#[test]
fn a_connection_the_client_makes_does_not_wait_for_ever() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let builder =
        zbus::blocking::connection::Builder::address(bus.address.as_str()).expect("bus address");

    let client = DbusManagerClient::connect_with(builder).expect("connect");

    assert_eq!(
        client.method_timeout(),
        Some(namtor_client::dbus_client::METHOD_TIMEOUT),
        "a daemon that stops answering would hang this client for good"
    );
    assert!(bus.daemon_is_running(), "and the handshake still ran");
}

/// With no service file the bus has nothing to start, and that is a different
/// problem with a different remedy: reinstall, not "look at the daemon's log".
#[test]
fn a_daemon_that_is_not_installed_is_reported_as_not_registered() {
    let Some(bus) = PrivateBus::start(Installed::Nothing) else {
        return;
    };

    let err = DbusManagerClient::connect_over(bus.connection())
        .err()
        .expect("there is no daemon to connect to");

    assert!(
        matches!(err, ManagerError::ServiceNotRegistered),
        "expected ServiceNotRegistered, got {err:?}"
    );
}

/// A daemon that is installed and dies on the way up must not look like one
/// that is not installed, and what the bus said about it has to survive to
/// the screen.
#[test]
fn a_daemon_that_fails_to_start_is_unavailable_and_says_why() {
    let Some(bus) = PrivateBus::start(Installed::Broken) else {
        return;
    };

    let err = DbusManagerClient::connect_over(bus.connection())
        .err()
        .expect("the daemon exits before it takes its name");

    match err {
        ManagerError::DaemonUnavailable(detail) => assert!(
            detail.contains(BUS_NAME),
            "the bus's own account must be kept: {detail}"
        ),
        other => panic!("expected DaemonUnavailable, got {other:?}"),
    }
}

/// Issue #43: the settings app unlocks the manager once, when it starts.
/// `Unlock` goes to `org.namtor.Access1` on the daemon's object.
#[test]
fn unlocking_reaches_the_daemon() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let unlocked = client.unlock();

    assert!(unlocked.is_ok(), "got {unlocked:?}\n{}", bus.log());
}

/// A wrong password or a dismissed dialog comes back from the daemon as
/// `org.namtor.Error.Denied`, and has to reach the app as that: it decides
/// between "locked, try again" and "the daemon is gone".
#[test]
fn a_refused_unlock_is_denied_and_not_a_transport_failure() {
    let Some(bus) = PrivateBus::start(Installed::Refusing) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let err = client.unlock().expect_err("the daemon refuses");

    assert!(
        matches!(err, ManagerError::Denied(_)),
        "expected Denied, got {err:?}\n{}",
        bus.log()
    );
}

/// Issue #58: no polkit agent, no polkit, a dialog nobody answered: the
/// daemon could ask nobody, and says so under a name of its own. That is not
/// the user refusing, and not the daemon being unreachable either; the app
/// has a different thing to say for each.
#[test]
fn an_unlock_nobody_could_be_asked_for_is_neither_a_refusal_nor_a_transport_failure() {
    let Some(bus) = PrivateBus::start(Installed::Agentless) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let err = client.unlock().expect_err("nobody could be asked");

    assert_eq!(
        err,
        ManagerError::UnlockUnavailable(NO_AGENT.into()),
        "the daemon's reason has to arrive as it was sent\n{}",
        bus.log()
    );
}

/// A second `Unlock` while the first is waiting for its dialog is refused at
/// once, as a state of the daemon: not a refusal by the user either.
#[test]
fn an_unlock_refused_because_one_is_waiting_is_a_state_error() {
    let Some(bus) = PrivateBus::start(Installed::AlreadyAsking) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let err = client.unlock().expect_err("one is waiting already");

    assert!(
        matches!(err, ManagerError::State(_)),
        "expected State, got {err:?}\n{}",
        bus.log()
    );
}

/// Issue #47: `GetFrame` goes to `org.namtor.Preview1` on the daemon's
/// object, takes the session id and brings back three values, not one
/// struct. The picture has to arrive sample for sample.
#[test]
fn the_preview_arrives_as_the_daemon_sent_it() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let frame = client.preview_frame(&SessionId(SESSION_CAPTURING.into()));

    assert_eq!(
        frame,
        Ok(Some(PreviewFrame {
            width: 4,
            height: 2,
            pixels: STAND_IN_PIXELS.to_vec(),
        })),
        "{}",
        bus.log()
    );
}

/// A session that has no frame yet answers `0, 0, []`. That is the ordinary
/// state of the first moments of every scan, not a failure.
#[test]
fn a_session_with_no_frame_yet_has_no_preview() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let frame = client.preview_frame(&SessionId(SESSION_STARTING.into()));

    assert_eq!(frame, Ok(None), "{}", bus.log());
}

/// The daemon answers the session's owner and nobody else. Its refusals have
/// to arrive as what they are, so that a caller can tell "not yours" from
/// "no such session" from "the daemon is gone".
#[test]
fn a_refused_preview_keeps_the_daemons_reason() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let not_ours = client.preview_frame(&SessionId(SESSION_OF_SOMEBODY_ELSE.into()));
    assert!(
        matches!(not_ours, Err(ManagerError::Denied(_))),
        "expected Denied, got {not_ours:?}\n{}",
        bus.log()
    );

    let unknown = client.preview_frame(&SessionId("no-such-session".into()));
    assert!(
        matches!(unknown, Err(ManagerError::SessionNotFound(_))),
        "expected SessionNotFound, got {unknown:?}\n{}",
        bus.log()
    );
}

/// Issue #51: `Recognize` goes to `org.namtor.Test1` on the daemon's object,
/// takes a uid and brings back four values, not one struct. Each of them has
/// to arrive as sent: the app builds a sentence out of them.
#[test]
fn a_recognition_test_arrives_as_the_daemon_sent_it() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    for (uid, verdict, similarity, liveness) in [
        (
            UID_RECOGNISED,
            RecognitionVerdict::Match,
            71,
            LivenessCheck::Passed,
        ),
        (
            UID_NOT_RECOGNISED,
            RecognitionVerdict::NoMatch,
            22,
            LivenessCheck::Passed,
        ),
        (
            UID_NOT_LIVE,
            RecognitionVerdict::NoMatch,
            0,
            LivenessCheck::Failed,
        ),
        (
            UID_NO_FACE,
            RecognitionVerdict::NoFace,
            0,
            LivenessCheck::NotChecked,
        ),
        (
            UID_NO_PROFILE,
            RecognitionVerdict::NoProfile,
            0,
            LivenessCheck::NotChecked,
        ),
    ] {
        let report = client.test_recognition(uid);
        assert_eq!(
            report,
            Ok(RecognitionReport {
                verdict,
                similarity_percent: similarity,
                accept_from_percent: 36,
                liveness,
            }),
            "uid {uid}\n{}",
            bus.log()
        );
        // `RecognitionReport` does not print its numbers, so a wrong one
        // would fail the comparison above without saying which.
        let report = report.expect("compared equal above");
        assert_eq!(
            (report.similarity_percent, report.accept_from_percent),
            (similarity, 36),
            "uid {uid}"
        );
    }
}

/// The daemon's refusals decide what the app shows: "unlock first", "not
/// yours", "the camera is in use" are three different sentences, and none of
/// them is "the daemon is gone".
#[test]
fn a_refused_recognition_test_keeps_the_daemons_reason() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let locked = client.test_recognition(UID_LOCKED);
    assert!(
        matches!(locked, Err(ManagerError::Challenge(_))),
        "expected Challenge, got {locked:?}\n{}",
        bus.log()
    );

    let not_ours = client.test_recognition(UID_OF_SOMEBODY_ELSE);
    assert!(
        matches!(not_ours, Err(ManagerError::Denied(_))),
        "expected Denied, got {not_ours:?}\n{}",
        bus.log()
    );

    let busy = client.test_recognition(UID_CAMERA_BUSY);
    assert!(
        matches!(busy, Err(ManagerError::CameraBusy(_))),
        "expected CameraBusy, got {busy:?}\n{}",
        bus.log()
    );
}

/// A verdict this build has no word for is not shown as one it has.
#[test]
fn a_recognition_reply_in_unknown_words_is_refused() {
    let Some(bus) = PrivateBus::start(Installed::Working) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let garbled = client.test_recognition(UID_GARBLED);

    assert!(
        matches!(garbled, Err(ManagerError::Transport(_))),
        "expected Transport, got {garbled:?}\n{}",
        bus.log()
    );
}

/// The app is updated and the daemon that was running is still the old one:
/// it has no `Test1`. That is a version mismatch with a known remedy, not a
/// daemon that cannot be reached.
#[test]
fn a_daemon_without_the_test_interface_is_a_version_mismatch() {
    let Some(bus) = PrivateBus::start(Installed::Outdated) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("connect");

    let missing = client.test_recognition(UID_RECOGNISED);

    assert!(
        matches!(missing, Err(ManagerError::IncompatibleVersion(_))),
        "expected IncompatibleVersion, got {missing:?}\n{}",
        bus.log()
    );
}

/// Issue #60. The settings app is newer than the daemon it reaches: the
/// handshake passes, because the v3 contract did not change, and then the
/// app asks for an interface that daemon never had. That is a version
/// mismatch, whose remedy is to restart the daemon. Reported as a failed
/// connection it sent people looking for a daemon that was running and
/// answering.
#[test]
fn a_daemon_without_the_unlock_interface_is_a_version_mismatch() {
    let Some(bus) = PrivateBus::start(Installed::Release039) else {
        return;
    };
    let client = DbusManagerClient::connect_over(bus.connection()).expect("the handshake passes");

    let unlock = client.unlock();
    assert!(
        matches!(unlock, Err(ManagerError::IncompatibleVersion(_))),
        "Unlock: expected IncompatibleVersion, got {unlock:?}\n{}",
        bus.log()
    );

    let preview = client.preview_frame(&namtor_client::types::SessionId("sess3-1".into()));
    assert!(
        matches!(preview, Err(ManagerError::IncompatibleVersion(_))),
        "GetFrame: expected IncompatibleVersion, got {preview:?}"
    );
}

/// The daemon's errors, as far as these tests raise them.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.namtor.Error")]
enum StandInError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Denied(String),
    Challenge(String),
    CameraBusy(String),
    SessionNotFound(String),
    UnlockUnavailable(String),
    State(String),
}

/// Users the stand-in knows, by what `Recognize` answers for them. Any
/// other uid has no profile.
const UID_RECOGNISED: u32 = 1000;
const UID_NOT_RECOGNISED: u32 = 1001;
const UID_NOT_LIVE: u32 = 1002;
const UID_NO_FACE: u32 = 1003;
const UID_NO_PROFILE: u32 = 1004;
const UID_LOCKED: u32 = 1005;
const UID_OF_SOMEBODY_ELSE: u32 = 1006;
const UID_CAMERA_BUSY: u32 = 1007;
const UID_GARBLED: u32 = 1008;

/// `org.namtor.Test1` as the stand-in serves it: the daemon's signature,
/// without a camera or anybody to recognise.
struct Test1;

#[zbus::interface(name = "org.namtor.Test1")]
impl Test1 {
    #[zbus(
        name = "Recognize",
        out_args("verdict", "similarity", "accept_from", "liveness")
    )]
    fn recognize(&self, uid: u32) -> Result<(String, u32, u32, String), StandInError> {
        let told = |verdict: &str, similarity: u32, liveness: &str| {
            Ok((verdict.to_string(), similarity, 36, liveness.to_string()))
        };
        match uid {
            UID_RECOGNISED => told("match", 71, "passed"),
            UID_NOT_RECOGNISED => told("no_match", 22, "passed"),
            UID_NOT_LIVE => told("no_match", 0, "failed"),
            UID_NO_FACE => told("no_face", 0, "not_checked"),
            UID_LOCKED => Err(StandInError::Challenge("org.namtor.manage".into())),
            UID_OF_SOMEBODY_ELSE => Err(StandInError::Denied("recognition test".into())),
            UID_CAMERA_BUSY => Err(StandInError::CameraBusy("the camera is in use".into())),
            UID_GARBLED => told("perhaps", 50, "passed"),
            _ => told("no_profile", 0, "not_checked"),
        }
    }
}

/// Sessions the stand-in knows, by what `GetFrame` answers for them.
const SESSION_CAPTURING: &str = "sess-capturing";
const SESSION_STARTING: &str = "sess-starting";
const SESSION_OF_SOMEBODY_ELSE: &str = "sess-of-somebody-else";

/// A 4x2 frame, every sample different, so that a reordered or truncated
/// buffer cannot pass for the right one.
const STAND_IN_PIXELS: [u8; 8] = [0, 40, 80, 120, 160, 200, 240, 255];

/// `org.namtor.Preview1` as the stand-in serves it: the daemon's signature,
/// without the daemon's knowledge of who owns what.
struct Preview1;

#[zbus::interface(name = "org.namtor.Preview1")]
impl Preview1 {
    #[zbus(name = "GetFrame", out_args("width", "height", "pixels"))]
    fn get_frame(&self, session: &str) -> Result<(u32, u32, Vec<u8>), StandInError> {
        match session {
            SESSION_CAPTURING => Ok((4, 2, STAND_IN_PIXELS.to_vec())),
            SESSION_STARTING => Ok((0, 0, Vec::new())),
            SESSION_OF_SOMEBODY_ELSE => Err(StandInError::Denied("preview".into())),
            other => Err(StandInError::SessionNotFound(other.into())),
        }
    }
}

/// What the daemon's words for "no agent" are; the client has to hand them
/// on as they came.
const NO_AGENT: &str = "no authentication agent is running in this session";

/// `org.namtor.Access1` as the stand-in serves it: what `Unlock` answers is
/// decided by the role.
struct Access1 {
    role: String,
}

#[zbus::interface(name = "org.namtor.Access1")]
impl Access1 {
    #[zbus(name = "Unlock")]
    fn unlock(&self) -> Result<(), StandInError> {
        match self.role.as_str() {
            "refusing" => Err(StandInError::Denied("org.namtor.manage".into())),
            "agentless" => Err(StandInError::UnlockUnavailable(NO_AGENT.into())),
            "already-asking" => Err(StandInError::State(
                "an unlock request of this connection is already waiting for its answer".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// `org.namtor.Manager3` as far as the handshake reads it.
struct Manager3 {
    version: u32,
}

#[zbus::interface(name = "org.namtor.Manager3")]
impl Manager3 {
    #[zbus(property, name = "ApiVersion")]
    fn api_version(&self) -> u32 {
        self.version
    }
}

/// Not a test of its own. The private bus starts `org.namtor.Manager` by
/// re-executing this binary with `--exact stand_in_daemon`, and [`ROLE_ENV`]
/// says what to be. In an ordinary run the variable is unset and this
/// returns at once.
#[test]
fn stand_in_daemon() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    if role == "broken" {
        std::process::exit(1);
    }

    let address = std::env::var("DBUS_STARTER_ADDRESS").expect("started by a bus");
    let mut builder = zbus::blocking::connection::Builder::address(address.as_str())
        .expect("bus address")
        .name(BUS_NAME)
        .expect("bus name")
        .serve_at(
            "/org/namtor/Manager",
            Manager3 {
                version: API_VERSION_V3,
            },
        )
        .expect("serve");
    // The released 0.3.9 daemon has the versioned interfaces only.
    if role != "release-0.3.9" {
        builder = builder
            .serve_at("/org/namtor/Manager", Access1 { role: role.clone() })
            .expect("serve access")
            .serve_at("/org/namtor/Manager", Preview1)
            .expect("serve preview");
    }
    if role != "outdated" && role != "release-0.3.9" {
        builder = builder
            .serve_at("/org/namtor/Manager", Test1)
            .expect("serve test");
    }
    let conn = builder.build().expect("take the name");

    // Serve until the bus goes away, and never outlive the test run by much.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let alive = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus.Peer"),
            "Ping",
            &(),
        );
        if alive.is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(0);
}
