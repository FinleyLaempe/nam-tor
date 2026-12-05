// SPDX-License-Identifier: GPL-3.0-only
//! What the fake bus can be told to do, over the wire and through the real
//! client: the things the settings app has to cope with and a test cannot
//! get from a daemon — a password dialog, a caller that is locked out again,
//! a scan the daemon stopped, a call that takes its time, a call that fails.

use std::time::{Duration, Instant};

use namtor_client::fake_bus::FakeBus;
use namtor_client::types::{ManagerError, ProfileId, SessionId};
use namtor_client::ManagerClient;

const UID: u32 = 1000;

fn enrol(bus: &FakeBus, name: &str) -> ProfileId {
    let session = bus.client.start_enrollment(UID, name).expect("start");
    ProfileId(bus.client.commit_profile(&session).expect("commit"))
}

// ---------------------------------------------------------------------------
// Unlocking
// ---------------------------------------------------------------------------

/// Unless told otherwise the fake behaves as the daemon does towards root:
/// nothing has to be unlocked.
#[test]
fn a_fresh_fake_asks_for_no_unlock() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let id = enrol(&bus, "Alice");
    bus.client.delete_profile(UID, &id).expect("delete");
    assert_eq!(bus.calls("Access1.Unlock"), 0);
}

#[test]
fn a_caller_that_has_to_unlock_is_challenged_until_it_has() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let id = enrol(&bus, "Alice");
    bus.require_unlock();

    // Everything that changes something is refused, in every interface.
    assert!(matches!(
        bus.client.delete_profile(UID, &id),
        Err(ManagerError::Challenge(_))
    ));
    assert!(matches!(
        bus.client.start_enrollment_v3(UID, "Bob"),
        Err(ManagerError::Challenge(_))
    ));
    assert!(matches!(
        bus.client.set_pam_service_enabled("polkit-1", true),
        Err(ManagerError::Challenge(_))
    ));
    assert!(matches!(
        bus.client.test_recognition(UID),
        Err(ManagerError::Challenge(_))
    ));
    // The daemon asks for the unlock before it says whether a session
    // exists.
    assert!(matches!(
        bus.client.poll_progress_v3("no-such-session"),
        Err(ManagerError::Challenge(_))
    ));
    assert!(matches!(
        bus.client
            .preview_frame(&SessionId("no-such-session".into())),
        Err(ManagerError::Challenge(_))
    ));
    // Reading is not.
    assert_eq!(bus.client.list_profiles().expect("list").len(), 1);
    assert!(bus.client.get_status().is_ok());
    assert!(bus.client.list_pam_services().is_ok());
    assert!(!bus.is_unlocked());

    bus.client.unlock().expect("the fake says yes");

    assert!(bus.is_unlocked());
    assert_eq!(bus.calls("Access1.Unlock"), 1);
    bus.client.delete_profile(UID, &id).expect("unlocked now");
    assert!(bus.client.list_profiles().expect("list").is_empty());
}

/// What a restart of the daemon does to a window that had unlocked.
#[test]
fn requiring_the_unlock_again_forgets_the_last_one() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    bus.require_unlock();
    bus.client.unlock().expect("unlock");
    let id = enrol(&bus, "Alice");

    bus.require_unlock();

    assert!(matches!(
        bus.client.delete_profile(UID, &id),
        Err(ManagerError::Challenge(_))
    ));
    bus.client.unlock().expect("unlock again, same connection");
    bus.client.delete_profile(UID, &id).expect("delete");
}

#[test]
fn an_unlock_is_answered_as_scripted() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    bus.require_unlock();

    for refusal in [
        ManagerError::Denied("org.namtor.manage".into()),
        ManagerError::UnlockUnavailable(
            "no authentication agent is running in this session".into(),
        ),
        ManagerError::State(
            "an unlock request of this connection is already waiting for its answer".into(),
        ),
    ] {
        bus.set_unlock(Err(refusal.clone()));
        assert_eq!(bus.client.unlock(), Err(refusal));
        assert!(!bus.is_unlocked(), "a refusal unlocks nothing");
    }

    bus.set_unlock(Ok(()));
    assert_eq!(bus.client.unlock(), Ok(()));
    assert!(bus.is_unlocked());
}

/// The dialog is up for as long as the person takes.
#[test]
fn an_unlock_can_be_made_to_take_time() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    bus.set_delay("Access1.Unlock", Duration::from_millis(200));

    let asked = Instant::now();
    bus.client.unlock().expect("unlock");

    assert!(asked.elapsed() >= Duration::from_millis(200));
}

/// A daemon from before the unlock existed.
#[test]
fn a_fake_without_the_unlock_interface_is_an_older_daemon() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    bus.remove_access().expect("remove Access1");

    assert!(matches!(
        bus.client.unlock(),
        Err(ManagerError::IncompatibleVersion(_))
    ));
    // The rest of it is still there.
    assert!(bus.client.list_profiles().is_ok());
}

/// The handshake an app runs when it connects, against the fake.
#[test]
fn the_connector_shakes_hands_and_hands_out_a_working_client() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    enrol(&bus, "Alice");
    let connect = bus.connector();

    // From another thread, as the settings app connects.
    let client = std::thread::spawn(connect)
        .join()
        .expect("thread")
        .expect("connect");

    assert_eq!(client.list_profiles().expect("list").len(), 1);
}

// ---------------------------------------------------------------------------
// The v3 scan
// ---------------------------------------------------------------------------

#[test]
fn a_scan_can_be_reviewed_resumed_and_saved() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let session = bus.client.start_enrollment_v3(UID, "Alice").expect("start");

    // Review is for a stopped scan.
    assert!(matches!(
        bus.client.review_enrollment_v3(&session.0),
        Err(ManagerError::State(_))
    ));
    bus.client.poll_progress_v3(&session.0).expect("poll");
    bus.client.stop_enrollment_v3(&session.0).expect("stop");
    let review = bus.client.review_enrollment_v3(&session.0).expect("review");
    assert_eq!(review.session, session.0);
    assert!(review.ready_to_save);

    bus.client.resume_enrollment_v3(&session.0).expect("resume");
    let progress = bus
        .client
        .poll_progress_v3(&session.0)
        .expect("poll")
        .expect("a capturing scan has progress");
    assert_eq!(progress.phase, "capturing");
    assert!(bus
        .client
        .preview_frame(&session)
        .expect("preview")
        .is_some());
    // Resuming a scan that is capturing is not an error.
    bus.client
        .resume_enrollment_v3(&session.0)
        .expect("resume twice");

    bus.client.stop_enrollment_v3(&session.0).expect("stop");
    let id = bus.client.commit_profile_v3(&session.0).expect("commit");
    let profiles = bus.client.list_profiles().expect("list");
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, "Alice", "saved under the scan's name");
    assert_eq!(profiles[0].id, id.0);
    // The session ended with the save.
    assert!(matches!(
        bus.client.poll_progress_v3(&session.0),
        Err(ManagerError::SessionNotFound(_))
    ));
}

/// Issue #57: the daemon stops a scan nobody has asked about for a while,
/// and says so at the next poll, every time, until it is resumed.
#[test]
fn a_scan_the_daemon_stopped_says_so_when_polled_and_resumes() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let session = bus.client.start_enrollment_v3(UID, "Alice").expect("start");
    bus.client.poll_progress_v3(&session.0).expect("poll");
    bus.client.poll_progress_v3(&session.0).expect("poll");

    bus.stop_unwatched();

    for _ in 0..2 {
        let progress = bus
            .client
            .poll_progress_v3(&session.0)
            .expect("poll")
            .expect("a stopped scan still answers");
        assert_eq!(progress.phase, "stopped");
        assert_eq!(progress.frames_seen, 2, "the last numbers, unchanged");
    }
    assert!(
        bus.client
            .preview_frame(&session)
            .expect("preview")
            .is_none(),
        "a stopped scan has no picture"
    );

    bus.client.resume_enrollment_v3(&session.0).expect("resume");
    let progress = bus
        .client
        .poll_progress_v3(&session.0)
        .expect("poll")
        .expect("progress");
    assert_eq!(progress.phase, "capturing");
    assert_eq!(progress.frames_seen, 3);
}

/// A stopped scan has given the camera up, so a resume can find it taken by
/// a face login. The daemon refuses with `CameraBusy` and keeps the session,
/// stopped and reviewable; the same resume works once the camera is free.
/// Scripted as a failure of that one method.
#[test]
fn a_resume_can_be_refused_for_a_busy_camera_and_the_scan_stays_stopped() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let session = bus.client.start_enrollment_v3(UID, "Alice").expect("start");
    bus.client.poll_progress_v3(&session.0).expect("poll");
    bus.client.stop_enrollment_v3(&session.0).expect("stop");
    let busy = ManagerError::CameraBusy("a face login is using the camera".into());
    bus.set_failure("Manager3.ResumeEnrollment", Some(busy.clone()));

    assert_eq!(bus.client.resume_enrollment_v3(&session.0), Err(busy));

    let progress = bus
        .client
        .poll_progress_v3(&session.0)
        .expect("poll")
        .expect("a stopped scan still answers");
    assert_eq!(progress.phase, "stopped", "the session is kept, stopped");
    assert!(
        bus.client.review_enrollment_v3(&session.0).is_ok(),
        "and reviewable"
    );

    bus.set_failure("Manager3.ResumeEnrollment", None);
    bus.client
        .resume_enrollment_v3(&session.0)
        .expect("the camera is free");
    let progress = bus
        .client
        .poll_progress_v3(&session.0)
        .expect("poll")
        .expect("progress");
    assert_eq!(progress.phase, "capturing");
}

// ---------------------------------------------------------------------------
// Delays, failures and counting
// ---------------------------------------------------------------------------

#[test]
fn a_delay_and_a_failure_apply_to_the_named_method_and_no_other() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    let id = enrol(&bus, "Alice");
    bus.set_delay("Manager.DeleteProfile", Duration::from_millis(150));
    bus.set_failure(
        "Manager.DeleteProfile",
        Some(ManagerError::State("the store is read-only".into())),
    );

    let asked = Instant::now();
    assert!(bus.client.list_profiles().is_ok());
    assert!(
        asked.elapsed() < Duration::from_millis(100),
        "another method is not delayed"
    );

    let asked = Instant::now();
    assert_eq!(
        bus.client.delete_profile(UID, &id),
        Err(ManagerError::State("the store is read-only".into()))
    );
    assert!(asked.elapsed() >= Duration::from_millis(150));
    assert_eq!(
        bus.client.list_profiles().expect("list").len(),
        1,
        "a call that fails changes nothing"
    );

    bus.set_delay("Manager.DeleteProfile", Duration::ZERO);
    bus.set_failure("Manager.DeleteProfile", None);
    bus.client.delete_profile(UID, &id).expect("delete");
    assert_eq!(bus.calls("Manager.DeleteProfile"), 2);
    assert_eq!(bus.calls("Manager.RenameProfile"), 0);
}

/// A daemon that is gone arrives as that, not as an answer from it.
#[test]
fn a_scripted_absence_is_a_daemon_that_is_unavailable() {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    bus.set_failure(
        "Manager.ListProfiles",
        Some(ManagerError::DaemonUnavailable("gone".into())),
    );

    assert!(matches!(
        bus.client.list_profiles(),
        Err(ManagerError::DaemonUnavailable(_))
    ));
}
