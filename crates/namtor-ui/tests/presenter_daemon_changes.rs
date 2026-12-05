// SPDX-License-Identifier: GPL-3.0-only
//! The presenter and what the 0.4.0 daemon does without being asked: it
//! stops a scan nobody is watching (issue #57), and after a restart it has
//! forgotten that this window unlocked it (issue #43).

mod common;

use std::sync::Arc;

use namtor_ui::fake::{FakeManagerClient, Mode};
use namtor_ui::{EnrollmentState, ProfilePresenter};

const UID: u32 = 1000;

fn scanning() -> (Arc<FakeManagerClient>, ProfilePresenter<FakeManagerClient>) {
    let client = Arc::new(FakeManagerClient::new());
    let mut presenter = ProfilePresenter::from_arc(Arc::clone(&client), UID);
    presenter.start_enrollment_v3("Alice");
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing
    );
    (client, presenter)
}

fn session_of(presenter: &ProfilePresenter<FakeManagerClient>) -> String {
    presenter
        .model()
        .enrollment_session_v3
        .clone()
        .expect("a session")
}

// ---------------------------------------------------------------------------
// Issue #57: a scan the daemon stopped
// ---------------------------------------------------------------------------

/// The daemon stops the capture of a scan it has not been asked about for a
/// few seconds, and the next poll says `stopped`. The presenter copied the
/// word into the view and stayed in `Capturing`: frozen numbers, no preview,
/// and a page still offering to stop a scan that had stopped.
#[test]
fn a_scan_the_daemon_stopped_is_stopped_here_too() {
    let (client, mut presenter) = scanning();
    presenter.poll_progress_v3();
    client.stop_unwatched(&session_of(&presenter));

    let changed = presenter.poll_progress_v3();

    assert!(changed, "the page has to be rendered again");
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Stopped,
        "the app follows the daemon"
    );
    assert_eq!(
        presenter
            .model()
            .enrollment_view_v3
            .as_ref()
            .map(|v| v.phase.as_str()),
        Some("stopped")
    );
    assert!(
        presenter.model().error.is_none(),
        "a pause is not a failure"
    );
    assert!(
        presenter.model().enrollment_session_v3.is_some(),
        "the session is still there to resume or review"
    );
}

/// From there the scan goes on as from a stop the person asked for.
#[test]
fn a_scan_the_daemon_stopped_can_be_resumed_or_reviewed() {
    let (client, mut presenter) = scanning();
    client.stop_unwatched(&session_of(&presenter));
    presenter.poll_progress_v3();

    presenter.resume_enrollment_v3();
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing
    );
    assert_eq!(
        client.v3_session_phase(&session_of(&presenter)).as_deref(),
        Some("capturing"),
        "the daemon was told"
    );

    client.stop_unwatched(&session_of(&presenter));
    presenter.poll_progress_v3();
    presenter.review_enrollment_v3();
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Reviewing
    );
}

// ---------------------------------------------------------------------------
// A resume that finds the camera taken
// ---------------------------------------------------------------------------

/// A stopped scan has given the camera up, so something else can have it
/// when Resume is pressed: a face login that is under way. The daemon then
/// refuses the resume with `CameraBusy` and keeps the session, stopped and
/// reviewable. The presenter used to answer any refused resume by failing
/// the scan, whose page offers "Try Again" from the name entry and Cancel:
/// what was scanned was as good as lost over a camera that is free again a
/// second later.
#[test]
fn a_resume_refused_for_a_busy_camera_keeps_the_scan_and_can_be_repeated() {
    let (client, mut presenter) = scanning();
    presenter.stop_enrollment_v3();
    let session = session_of(&presenter);
    client.set_mode(Mode::CameraBusy("a face login is using the camera".into()));

    presenter.resume_enrollment_v3();

    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Stopped,
        "the scan is where it was"
    );
    assert_eq!(
        presenter.model().enrollment_session_v3.as_deref(),
        Some(session.as_str()),
        "with its session"
    );
    assert_eq!(
        client.v3_session_phase(&session).as_deref(),
        Some("stopped"),
        "which the daemon was not told to drop"
    );
    let error = presenter
        .model()
        .error
        .as_ref()
        .expect("the page has to say why nothing happened");
    assert_eq!(error.title, "Camera is busy", "in the words used elsewhere");
    assert!(!presenter.needs_unlock());

    // Still busy: the same again, and still nothing is lost.
    presenter.resume_enrollment_v3();
    assert_eq!(presenter.model().enrollment_state, EnrollmentState::Stopped);
    assert!(presenter.model().error.is_some());

    // The camera is free: the same Resume works, and the complaint is gone.
    client.set_mode(Mode::Normal);
    presenter.resume_enrollment_v3();
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing
    );
    assert!(
        presenter.model().error.is_none(),
        "a camera that is no longer busy is no longer said to be"
    );
    assert_eq!(
        client.v3_session_phase(&session).as_deref(),
        Some("capturing")
    );
}

/// From the Review page the same refusal leads to the stopped page: that is
/// where a scan that is neither capturing nor being saved is shown, where
/// the reason has its place, and where Resume and Review are both offered.
#[test]
fn a_resume_refused_from_the_review_leads_back_to_the_stopped_scan() {
    let (client, mut presenter) = scanning();
    presenter.stop_enrollment_v3();
    presenter.review_enrollment_v3();
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Reviewing
    );
    client.set_mode(Mode::CameraBusy("a face login is using the camera".into()));

    presenter.resume_enrollment_v3();

    assert_eq!(presenter.model().enrollment_state, EnrollmentState::Stopped);
    assert!(presenter.model().enrollment_session_v3.is_some());
    assert_eq!(
        presenter.model().error.as_ref().map(|e| e.title.as_str()),
        Some("Camera is busy")
    );

    // And it can be reviewed again, or saved, as before.
    client.set_mode(Mode::Normal);
    presenter.review_enrollment_v3();
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Reviewing
    );
    presenter.save_profile_v3();
    assert_eq!(presenter.model().enrollment_state, EnrollmentState::Setup);
    assert!(client.has_profile("Alice"));
}

/// Any other refusal of a resume still fails the scan: the daemon said
/// nothing about the session being kept.
#[test]
fn a_resume_refused_for_another_reason_still_fails_the_scan() {
    let (client, mut presenter) = scanning();
    presenter.stop_enrollment_v3();
    client.set_mode(Mode::PolkitDenied("org.namtor.manage".into()));

    presenter.resume_enrollment_v3();

    assert!(matches!(
        presenter.model().enrollment_state,
        EnrollmentState::Error(_)
    ));
}

// ---------------------------------------------------------------------------
// Issue #43: a window the daemon no longer knows
// ---------------------------------------------------------------------------

/// A poll that is challenged is not a dropped call to ride out: the daemon
/// was restarted, the session went with it, and three more polls change
/// nothing. The scan ends at once.
#[test]
fn a_challenged_poll_ends_the_scan_at_once() {
    let (client, mut presenter) = scanning();
    client.set_mode(Mode::Locked("org.namtor.manage".into()));

    let changed = presenter.poll_progress_v3();

    assert!(changed, "the page has to be rendered again");
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Setup,
        "there is no scan any more"
    );
    assert!(presenter.model().enrollment_session_v3.is_none());
}

/// The page says why the scan is not capturing, and stops saying it when it
/// is no longer true.
#[test]
fn a_scan_the_daemon_stopped_says_why_until_it_goes_on() {
    use namtor_ui::ScanPause;

    let (client, mut presenter) = scanning();
    assert_eq!(presenter.model().scan_pause, None);
    client.stop_unwatched(&session_of(&presenter));
    presenter.poll_progress_v3();
    assert_eq!(presenter.model().scan_pause, Some(ScanPause::Unwatched));

    presenter.resume_enrollment_v3();
    assert_eq!(presenter.model().scan_pause, None, "capturing again");

    // A stop the person asked for is not a pause.
    presenter.stop_enrollment_v3();
    assert_eq!(presenter.model().enrollment_state, EnrollmentState::Stopped);
    assert_eq!(presenter.model().scan_pause, None);

    // Reviewed, or given up: nothing is paused any more.
    presenter.resume_enrollment_v3();
    client.stop_unwatched(&session_of(&presenter));
    presenter.poll_progress_v3();
    presenter.review_enrollment_v3();
    assert_eq!(presenter.model().scan_pause, None, "reviewing");

    let (client, mut presenter) = scanning();
    client.stop_unwatched(&session_of(&presenter));
    presenter.poll_progress_v3();
    presenter.cancel_enrollment_v3();
    assert_eq!(presenter.model().scan_pause, None, "cancelled");
}

/// A challenge is something the app has to act on: unlock again. It is
/// remembered until that has happened.
#[test]
fn a_challenge_is_remembered_until_the_window_has_unlocked_again() {
    let (client, mut presenter) = scanning();
    assert!(!presenter.needs_unlock());
    client.set_mode(Mode::Locked("org.namtor.manage".into()));

    presenter.poll_progress_v3();
    assert!(presenter.needs_unlock());

    client.set_mode(Mode::Normal);
    presenter.unlocked();
    assert!(!presenter.needs_unlock());
    assert!(presenter.model().error.is_none());
}

/// Every action that is challenged says so, whatever page it came from, and
/// leaves no scan behind: the daemon that ran it is gone.
#[test]
fn any_challenged_action_asks_for_the_unlock_and_ends_the_scan() {
    type Action = fn(&mut ProfilePresenter<FakeManagerClient>);
    let actions: [(&str, Action); 9] = [
        ("stop", |p| {
            p.stop_enrollment_v3();
        }),
        ("cancel", |p| {
            p.cancel_enrollment_v3();
        }),
        ("discard", |p| {
            p.discard_enrollment_v3();
        }),
        ("save", |p| {
            p.stop_enrollment_v3();
            p.client()
                .set_mode(Mode::Locked("org.namtor.manage".into()));
            p.save_profile_v3();
        }),
        ("review", |p| {
            p.stop_enrollment_v3();
            p.client()
                .set_mode(Mode::Locked("org.namtor.manage".into()));
            p.review_enrollment_v3();
        }),
        ("resume", |p| {
            p.stop_enrollment_v3();
            p.client()
                .set_mode(Mode::Locked("org.namtor.manage".into()));
            p.resume_enrollment_v3();
        }),
        ("delete", |p| {
            p.delete_profile("id-1");
        }),
        ("enable", |p| {
            p.enable_profile("id-1", false);
        }),
        ("rename", |p| {
            p.rename_profile("id-1", "Other");
        }),
    ];
    for (name, action) in actions {
        let (client, mut presenter) = scanning();
        // The three that stop first do so while still unlocked, then lock.
        if !matches!(name, "save" | "review" | "resume") {
            client.set_mode(Mode::Locked("org.namtor.manage".into()));
        }

        action(&mut presenter);

        assert!(presenter.needs_unlock(), "{name}: the unlock is asked for");
        assert_eq!(
            presenter.model().enrollment_state,
            EnrollmentState::Setup,
            "{name}: no scan is left"
        );
        assert!(
            presenter.model().enrollment_session_v3.is_none(),
            "{name}: nor its session"
        );
    }
}

/// An ordinary failure asks for no unlock.
#[test]
fn a_failure_that_is_not_a_challenge_asks_for_no_unlock() {
    let (client, mut presenter) = scanning();
    client.set_mode(Mode::PolkitDenied("org.namtor.manage".into()));
    presenter.stop_enrollment_v3();
    presenter.delete_profile("id-1");
    client.set_mode(Mode::DaemonDown("gone".into()));
    for _ in 0..5 {
        presenter.poll_progress_v3();
    }
    assert!(!presenter.needs_unlock());
}

// ---------------------------------------------------------------------------
// Off the GTK thread: an action on a copy, an answer that comes late
// ---------------------------------------------------------------------------

/// The app runs an action on a copy of the presenter on a worker thread and
/// takes the outcome over. What comes back is what the same call would have
/// left behind made in place.
#[test]
fn an_action_run_on_a_fork_elsewhere_leaves_what_it_would_have_left_here() {
    let client = Arc::new(FakeManagerClient::new());
    let mut presenter = ProfilePresenter::from_arc(Arc::clone(&client), UID);
    let mut in_place = ProfilePresenter::from_arc(Arc::new(FakeManagerClient::new()), UID);

    let fork = presenter.fork();
    let fork = std::thread::spawn(move || {
        fork.run(|p| {
            p.start_enrollment_v3("Alice");
            p.poll_progress_v3();
        })
    })
    .join()
    .expect("the worker");
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Setup,
        "nothing changes here until the outcome is joined"
    );
    presenter.join(fork);

    in_place.start_enrollment_v3("Alice");
    in_place.poll_progress_v3();
    assert_eq!(presenter.model(), in_place.model());
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing
    );
    assert!(client.has_v3_session(&session_of(&presenter)));

    // What a fork learns besides the model comes back too.
    client.set_mode(Mode::Locked("org.namtor.manage".into()));
    let fork = presenter.fork().run(|p| {
        p.stop_enrollment_v3();
    });
    presenter.join(fork);
    assert!(presenter.needs_unlock());
}

/// A presenter can start life on a worker thread, as the app's does: the
/// first refresh is a handful of calls to a daemon that may only just be
/// starting.
#[test]
fn a_fork_can_be_the_first_state_of_a_presenter() {
    use namtor_ui::{ManagerClient, PresenterFork};

    let client = Arc::new(FakeManagerClient::new());
    let session = client.start_enrollment(UID, "Alice").expect("start");
    client.commit_profile(&session).expect("commit");

    let fork = std::thread::spawn({
        let client = Arc::clone(&client);
        move || {
            PresenterFork::new(client, UID).run(|p| {
                p.refresh();
            })
        }
    })
    .join()
    .expect("the worker");
    let presenter = fork.into_presenter();

    assert_eq!(presenter.uid(), UID);
    assert_eq!(presenter.model().profiles.len(), 1);
    assert!(presenter.model().system.is_some());
}

/// The poll is asked off the GTK thread, so its answer can arrive after the
/// scan it was about has been stopped, cancelled or replaced. Such an answer
/// changes nothing — least of all one that says "stopped" about a scan that
/// has been resumed since.
#[test]
fn a_poll_answer_that_comes_too_late_changes_nothing() {
    use namtor_ui::EnrollmentProgressV3;

    let stopped = |session: &str| EnrollmentProgressV3 {
        session: session.to_string(),
        phase: "stopped".into(),
        quality_percent: 1,
        diversity_percent: 2,
        frames_seen: 3,
        frames_accepted: 3,
        frames_rejected: 0,
        quality_bucket: 0,
        guidance: "capturing".into(),
    };

    // No scan: nothing to ask, nothing to apply.
    let mut idle = ProfilePresenter::new(FakeManagerClient::new(), UID);
    assert!(idle.poll_request_v3().is_none());
    assert!(idle.preview_request_v3().is_none());
    assert!(!idle.apply_poll_v3("sess-1", Ok(Some(stopped("sess-1")))));
    assert_eq!(idle.model().enrollment_state, EnrollmentState::Setup);

    // A scan that is capturing: the request names it.
    let (_client, mut presenter) = scanning();
    let session = session_of(&presenter);
    let (asked, _) = presenter.poll_request_v3().expect("capturing");
    assert_eq!(asked, session);
    assert_eq!(
        presenter.preview_request_v3().expect("capturing").0 .0,
        session
    );

    // An answer about some other session.
    let before = presenter.model().clone();
    assert!(!presenter.apply_poll_v3("sess-old", Ok(Some(stopped("sess-old")))));
    assert_eq!(presenter.model(), &before);

    // An answer about this one, after the person stopped it.
    presenter.stop_enrollment_v3();
    assert!(presenter.poll_request_v3().is_none(), "stopped: no poll");
    assert!(presenter.preview_request_v3().is_none());
    let before = presenter.model().clone();
    assert!(!presenter.apply_poll_v3(
        &session,
        Err(namtor_ui::ManagerError::DaemonUnavailable("late".into()))
    ));
    assert_eq!(presenter.model(), &before);
}

/// A daemon that has stopped answering mid-scan: the app gives up on it and
/// says so, with the steps that go with a daemon that is not there.
#[test]
fn a_scan_whose_polls_go_unanswered_is_failed_and_says_why() {
    let (_client, mut presenter) = scanning();

    presenter.fail_scan_unanswered();

    assert!(matches!(
        presenter.model().enrollment_state,
        EnrollmentState::Error(_)
    ));
    let error = presenter.model().error.as_ref().expect("an error to read");
    assert_eq!(error.title, "Daemon unavailable");
    assert!(error.recovery.is_some(), "and what to do about it");

    // Not while nothing is capturing.
    let mut idle = ProfilePresenter::new(FakeManagerClient::new(), UID);
    idle.fail_scan_unanswered();
    assert_eq!(idle.model().enrollment_state, EnrollmentState::Setup);
    assert!(idle.model().error.is_none());
}

// ---------------------------------------------------------------------------
// A daemon that is gone is asked once, not five times
// ---------------------------------------------------------------------------

/// Reading everything the pages show is five calls. Since the connection
/// gives up on a call that is not answered (issue #45), a daemon that has
/// died costs the wait for one of them; asked the other four as well it
/// would cost five times that, with the window's controls off for as long.
/// The first call that shows the daemon gone ends the reading, and the pages
/// say that the daemon is not running.
#[test]
fn a_refresh_stops_asking_a_daemon_that_is_gone() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::ManagerError;

    for gone in [
        ManagerError::DaemonUnavailable("the daemon did not answer in time".into()),
        ManagerError::ServiceNotRegistered,
    ] {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let mut presenter = ProfilePresenter::new(bus.observer(), UID);
        presenter.refresh();
        assert!(
            presenter
                .model()
                .system
                .as_ref()
                .is_some_and(|s| s.daemon_running),
            "precondition: read from a daemon that is there"
        );
        let asked = |method: &str| bus.calls(method);
        let (status, services, protection) = (
            asked("Manager.GetStatus"),
            asked("Manager2.ListPamServices"),
            asked("Manager2.GetProtectionStatus"),
        );
        bus.set_failure("Manager.ListProfiles", Some(gone.clone()));

        presenter.refresh();

        assert_eq!(
            (
                asked("Manager.GetStatus"),
                asked("Manager2.ListPamServices"),
                asked("Manager2.GetProtectionStatus"),
            ),
            (status, services, protection),
            "{gone:?}: a daemon that is gone was asked again"
        );
        let model = presenter.model();
        assert!(model.error.is_some(), "{gone:?}: the page says why");
        assert!(model.status.is_none(), "{gone:?}");
        assert!(
            model.system.as_ref().is_some_and(|s| !s.daemon_running),
            "{gone:?}: the System page says the daemon is not running"
        );
    }
}

/// An error that is the daemon's answer is no reason to stop reading: the
/// daemon is there.
#[test]
fn a_refresh_goes_on_after_an_answer_that_is_an_error() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::ManagerError;

    let bus = FakeBus::spawn().expect("spawn fake bus");
    let mut presenter = ProfilePresenter::new(bus.observer(), UID);
    bus.set_failure(
        "Manager.ListProfiles",
        Some(ManagerError::State("the store is being repaired".into())),
    );

    presenter.refresh();

    assert!(presenter.model().error.is_some());
    assert!(presenter.model().status.is_some(), "the status was read");
    assert!(
        !presenter.model().pam_services.is_empty(),
        "and the services"
    );
    assert!(presenter
        .model()
        .system
        .as_ref()
        .is_some_and(|s| s.daemon_running));
}
