// SPDX-License-Identifier: GPL-3.0-only
//! The in-memory fake, for the two things the daemon does since 0.4.0 that a
//! presenter test has to be able to arrange: a caller that is locked out,
//! and a scan the daemon stopped by itself.

use namtor_client::fake::{FakeManagerClient, Mode};
use namtor_client::types::{ManagerError, ProfileId, SessionId};
use namtor_client::ManagerClient;

const UID: u32 = 1000;

/// Unlocked once, and not any more: every call that needs the unlock is
/// challenged, a step of a running session included, and reading still
/// works.
#[test]
fn a_locked_fake_challenges_what_needs_the_unlock_and_still_lists() {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment_v3(UID, "Alice").expect("start");
    fake.set_mode(Mode::Locked("org.namtor.manage".into()));

    let challenged = |result: Result<(), ManagerError>| {
        assert!(
            matches!(result, Err(ManagerError::Challenge(_))),
            "expected a challenge, got {result:?}"
        );
    };
    challenged(fake.start_enrollment_v3(UID, "Bob").map(|_| ()));
    challenged(fake.delete_profile(UID, &ProfileId("id-1".into())));
    challenged(fake.set_pam_service_enabled("sddm", true).map(|_| ()));
    challenged(fake.test_recognition(UID).map(|_| ()));
    challenged(fake.poll_progress_v3(&session.0).map(|_| ()));
    challenged(fake.stop_enrollment_v3(&session.0));
    challenged(fake.cancel_enrollment_v3(&session.0));
    challenged(
        fake.preview_frame(&SessionId(session.0.clone()))
            .map(|_| ()),
    );

    assert!(fake.list_profiles().is_ok());
    assert!(fake.get_status().is_ok());
    assert!(fake.list_pam_services().is_ok());

    // Unlocked again, the session is where it was.
    fake.set_mode(Mode::Normal);
    assert_eq!(
        fake.v3_session_phase(&session.0).as_deref(),
        Some("capturing")
    );
}

/// Issue #57: a scan the daemon stopped answers every poll with `stopped`
/// until it is resumed.
#[test]
fn a_scan_the_daemon_stopped_says_so_at_every_poll_until_resumed() {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment_v3(UID, "Alice").expect("start");
    let first = fake.poll_progress_v3(&session.0).expect("poll");
    assert_eq!(first.expect("progress").phase, "capturing");

    fake.stop_unwatched(&session.0);

    for _ in 0..2 {
        let progress = fake
            .poll_progress_v3(&session.0)
            .expect("poll")
            .expect("a stopped scan still answers");
        assert_eq!(progress.phase, "stopped");
        assert_eq!(progress.session, session.0);
    }
    assert_eq!(
        fake.preview_frame(&SessionId(session.0.clone()))
            .expect("preview"),
        None,
        "a stopped scan has no picture"
    );

    fake.resume_enrollment_v3(&session.0).expect("resume");
    assert_eq!(
        fake.v3_session_phase(&session.0).as_deref(),
        Some("capturing")
    );
    assert!(
        fake.poll_progress_v3(&session.0).expect("poll").is_none(),
        "capturing again, with nothing new yet"
    );
    // Resuming a scan that is capturing is not an error, as with the daemon.
    fake.resume_enrollment_v3(&session.0).expect("resume twice");
}

/// A resume that finds the camera taken: `Mode::CameraBusy` set for the
/// length of the call. The session is still stopped afterwards, and the same
/// resume works when the mode is back to normal.
#[test]
fn a_resume_can_be_refused_for_a_busy_camera_and_the_scan_stays_stopped() {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment_v3(UID, "Alice").expect("start");
    fake.stop_enrollment_v3(&session.0).expect("stop");

    fake.set_mode(Mode::CameraBusy("a face login is using the camera".into()));
    assert_eq!(
        fake.resume_enrollment_v3(&session.0),
        Err(ManagerError::CameraBusy(
            "a face login is using the camera".into()
        ))
    );
    assert_eq!(
        fake.v3_session_phase(&session.0).as_deref(),
        Some("stopped")
    );
    assert!(
        fake.review_enrollment_v3(&session.0).is_ok(),
        "still reviewable"
    );

    fake.set_mode(Mode::Normal);
    fake.resume_enrollment_v3(&session.0)
        .expect("the camera is free");
    assert_eq!(
        fake.v3_session_phase(&session.0).as_deref(),
        Some("capturing")
    );
}

/// Stopping a scan that is not capturing changes nothing.
#[test]
fn only_a_capturing_scan_is_stopped_for_being_unwatched() {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment_v3(UID, "Alice").expect("start");
    fake.cancel_enrollment_v3(&session.0).expect("cancel");

    fake.stop_unwatched(&session.0);
    fake.stop_unwatched("no-such-session");

    assert_eq!(
        fake.v3_session_phase(&session.0).as_deref(),
        Some("cancelled")
    );
}
