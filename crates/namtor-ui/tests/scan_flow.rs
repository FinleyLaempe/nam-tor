// SPDX-License-Identifier: GPL-3.0-only
//! The enrollment flow as the settings app runs it: the real controller,
//! the real buttons, a real D-Bus connection to
//! `namtor_client::fake_bus::FakeBus`.
//!
//! What is checked here is what only the controller decides: which page is
//! on top, when the timers run, and what the window does while the daemon
//! takes its time.

mod common;

use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use libadwaita::prelude::*;
use namtor_client::fake_bus::FakeBus;
use namtor_ui::app::AppController;

/// The app, online against `bus`, and its window.
fn open_app(bus: &FakeBus, id: &str) -> (namtor_ui::app::ControllerRc, gtk4::Widget) {
    let app = libadwaita::Application::builder()
        .application_id(format!("org.namtor.test.scanflow.{id}"))
        .build();
    // The application is kept for the life of the test thread: the window
    // belongs to it.
    std::mem::forget(app.hold());
    let rc = AppController::new_online_for_test(&app, bus.observer());
    let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
    (rc, root)
}

/// The title of the page on top of the navigation stack.
fn page_on_top(rc: &namtor_ui::app::ControllerRc) -> String {
    rc.borrow()
        .shell_for_test()
        .navigation_view()
        .visible_page()
        .map(|page| page.title().to_string())
        .unwrap_or_default()
}

/// The widget tree of the page on top of the navigation stack.
fn top_page(rc: &namtor_ui::app::ControllerRc) -> gtk4::Widget {
    rc.borrow()
        .shell_for_test()
        .navigation_view()
        .visible_page()
        .expect("a page on top")
        .upcast()
}

/// Enroll Face, a name, Start: leaves the app on the capture page.
fn start_a_scan(rc: &namtor_ui::app::ControllerRc, root: &gtk4::Widget, name: &str) {
    common::press(root, "_Enroll Face");
    assert!(
        common::pump_until(common::SETTLE, || {
            common::first_widget_of_type::<libadwaita::EntryRow>(root).is_some()
        }),
        "the name entry never appeared"
    );
    common::first_widget_of_type::<libadwaita::EntryRow>(root)
        .expect("the name entry")
        .set_text(name);
    common::press(root, "_Start Enrollment");
    assert!(
        common::pump_until(common::SETTLE, || {
            common::button_labelled(&top_page(rc), "_Stop and review").is_some()
        }),
        "the capture page never appeared; the window says:\n{}",
        common::text_of(root)
    );
}

/// Stop, then Review: leaves the app on the Review page.
fn stop_and_review(rc: &namtor_ui::app::ControllerRc, root: &gtk4::Widget) {
    common::press(root, "_Stop and review");
    common::press(root, "_Review Enrollment");
    assert!(
        common::pump_until(common::SETTLE, || page_on_top(rc) == "Review"),
        "the Review page never came up, on top is {:?}",
        page_on_top(rc)
    );
}

/// Issue #48: Stop, Review, Resume Capture. The scan runs again, so the page
/// the person looks at has to be the capture page, with the preview on it.
/// The Review page used to stay on top while the scan, its poll and its
/// preview ran on the page underneath, and the only way off it was Back,
/// which cancels the enrollment.
#[test]
fn resuming_from_the_review_page_puts_the_capture_page_on_top() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "resume");
        start_a_scan(&rc, &root, "Alice");
        assert_eq!(page_on_top(&rc), "Enroll Face");
        stop_and_review(&rc, &root);

        common::press(&root, "_Resume Capture");

        assert!(
            common::pump_until(common::SETTLE, || page_on_top(&rc) == "Enroll Face"),
            "after Resume Capture the page on top is {:?}",
            page_on_top(&rc)
        );
        let page = top_page(&rc);
        assert!(
            common::button_labelled(&page, "_Stop and review").is_some(),
            "the page on top is the capture page:\n{}",
            common::text_of(&page)
        );
        let picture = common::first_widget_of_type::<gtk4::Picture>(&page)
            .expect("the preview is on the page on top");
        assert!(
            common::pump_until(common::SETTLE, || picture.paintable().is_some()),
            "the preview on the visible page was never filled in"
        );
        // The Review page is gone from the stack, not merely covered: Back
        // from the capture page leads to the settings, as before the review.
        let stack = rc.borrow().shell_for_test().navigation_view().clone();
        let pages = stack.navigation_stack().n_items();
        assert_eq!(pages, 2, "settings and the capture page, nothing else");
        assert!(Rc::strong_count(&rc) > 0 && rc.try_borrow_mut().is_ok());

        // And the flow goes on from there as it would have without the
        // detour: stop, review, save.
        stop_and_review(&rc, &root);
        common::press(&root, "_Save Profile");
        assert!(
            common::pump_until(common::SETTLE, || page_on_top(&rc) == "Nam-tor"),
            "after saving the app is back on its settings, on top is {:?}",
            page_on_top(&rc)
        );
        common::wait_for_text(&root, "Alice");
        common::pump_for(Duration::from_millis(50));
    });
}

/// Cancel is a way out: of the scan, and of the page it is on. Every Cancel
/// in the flow ends on the settings, with nothing of the scan left behind.
#[test]
fn cancelling_leaves_the_enrollment_pages_from_every_step() {
    common::run_gtk_test(|| {
        type Step = fn(&namtor_ui::app::ControllerRc, &gtk4::Widget);
        let steps: [(&str, Step, &str); 4] = [
            (
                "the name entry",
                |_, root| common::press(root, "_Enroll Face"),
                "_Cancel",
            ),
            (
                "the capture page",
                |rc, root| start_a_scan(rc, root, "Alice"),
                "Cancel",
            ),
            (
                "the stopped page",
                |rc, root| {
                    start_a_scan(rc, root, "Alice");
                    common::press(root, "_Stop and review");
                    common::wait_for_text(root, "Enrollment stopped");
                },
                "Cancel",
            ),
            (
                "the review page",
                |rc, root| {
                    start_a_scan(rc, root, "Alice");
                    stop_and_review(rc, root);
                },
                "_Discard",
            ),
        ];
        for (name, reach, way_out) in steps {
            let bus = FakeBus::spawn().expect("spawn fake bus");
            let (rc, root) = open_app(&bus, "cancel");
            reach(&rc, &root);
            assert!(
                common::pump_until(common::SETTLE, || page_on_top(&rc) != "Nam-tor"),
                "{name}: an enrollment page is on top"
            );

            common::press(&top_page(&rc), way_out);

            assert!(
                common::pump_until(common::SETTLE, || page_on_top(&rc) == "Nam-tor"),
                "{name}: after {way_out:?} the page on top is still {:?}",
                page_on_top(&rc)
            );
            let stack = rc.borrow().shell_for_test().navigation_view().clone();
            assert_eq!(
                stack.navigation_stack().n_items(),
                1,
                "{name}: only the settings are left on the stack"
            );
            // The daemon was told to drop the session, where there was one:
            // camera and emitter are on until it is.
            let started = bus.calls("Manager3.StartEnrollment");
            assert_eq!(
                bus.calls("Manager3.CancelEnrollment"),
                started,
                "{name}: every session that was started was cancelled"
            );
            // And the page is not left running underneath: nothing polls a
            // scan that is over.
            let polls = bus.calls("Manager3.PollProgress");
            let frames = bus.calls("Preview1.GetFrame");
            common::pump_for(Duration::from_millis(700));
            assert_eq!(bus.calls("Manager3.PollProgress"), polls, "{name}");
            assert_eq!(bus.calls("Preview1.GetFrame"), frames, "{name}");
            assert!(rc.try_borrow_mut().is_ok(), "{name}");

            // The next enrollment starts from the name entry, on a page of
            // its own.
            common::press(&root, "_Enroll Face");
            assert!(
                common::pump_until(common::SETTLE, || {
                    page_on_top(&rc) == "Enroll Face"
                        && common::button_labelled(&top_page(&rc), "_Start Enrollment").is_some()
                }),
                "{name}: Enroll Face opens the name entry again, on top is {:?}:\n{}",
                page_on_top(&rc),
                common::text_of(&top_page(&rc))
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Issue #57: a scan the daemon stopped
// ---------------------------------------------------------------------------

/// The daemon stops the capture of a scan it has not been asked about for a
/// few seconds, and the next poll says so. The app follows: the stopped
/// page, which says why the scan is not running, with nothing polling and no
/// preview being fetched. From there the scan can be resumed.
#[test]
fn a_scan_the_daemon_stopped_shows_the_stopped_page_and_can_be_resumed() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "paused");
        start_a_scan(&rc, &root, "Alice");
        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Manager3.PollProgress") >= 1),
            "the scan is being polled"
        );

        bus.stop_unwatched();

        common::wait_for_text(&top_page(&rc), "The scan was paused");
        let page = top_page(&rc);
        let text = common::text_of(&page);
        assert_eq!(page_on_top(&rc), "Enroll Face");
        assert!(
            text.contains("camera was switched off") && text.contains("Nothing is lost"),
            "the page says why, and that nothing is lost:\n{text}"
        );
        for way_on in ["_Review Enrollment", "Resume _Scan", "Cancel"] {
            assert!(
                common::button_labelled(&page, way_on).is_some(),
                "the stopped page offers {way_on:?}:\n{text}"
            );
        }
        assert!(
            common::button_labelled(&page, "_Stop and review").is_none(),
            "and no longer offers to stop a scan that has stopped"
        );
        assert_eq!(
            common::count_widgets_of_type::<gtk4::Picture>(&page),
            0,
            "no preview of a camera that is off"
        );
        assert!(
            !text.contains("Enrollment failed"),
            "a pause is not a failure:\n{text}"
        );

        // The timers have ended with the capture.
        common::pump_for(Duration::from_millis(700));
        let polls = bus.calls("Manager3.PollProgress");
        let frames = bus.calls("Preview1.GetFrame");
        common::pump_for(Duration::from_millis(900));
        assert_eq!(bus.calls("Manager3.PollProgress"), polls, "still polling");
        assert_eq!(bus.calls("Preview1.GetFrame"), frames, "still fetching");

        // Resume: the capture page again, polled again, and the daemon was
        // told.
        common::press(&page, "Resume _Scan");
        assert!(
            common::pump_until(common::SETTLE, || {
                common::button_labelled(&top_page(&rc), "_Stop and review").is_some()
            }),
            "the capture page did not come back:\n{}",
            common::text_of(&top_page(&rc))
        );
        assert_eq!(bus.calls("Manager3.ResumeEnrollment"), 1);
        assert!(
            common::pump_until(common::SETTLE, || {
                bus.calls("Manager3.PollProgress") > polls
            }),
            "the resumed scan is polled again"
        );
        assert!(
            !common::text_of(&top_page(&rc)).contains("The scan was paused"),
            "and the page no longer says it is paused"
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// The same on the review side: a paused scan can be reviewed and saved
/// without being resumed first.
#[test]
fn a_scan_the_daemon_stopped_can_be_reviewed_and_saved() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "paused.review");
        start_a_scan(&rc, &root, "Alice");
        bus.stop_unwatched();
        common::wait_for_text(&top_page(&rc), "The scan was paused");

        common::press(&top_page(&rc), "_Review Enrollment");
        assert!(
            common::pump_until(common::SETTLE, || page_on_top(&rc) == "Review"),
            "on top is {:?}",
            page_on_top(&rc)
        );
        common::press(&root, "_Save Profile");
        assert!(
            common::pump_until(common::SETTLE, || page_on_top(&rc) == "Nam-tor"),
            "on top is {:?}",
            page_on_top(&rc)
        );
        common::wait_for_text(&root, "Alice");
    });
}

// ---------------------------------------------------------------------------
// A resume that finds the camera taken
// ---------------------------------------------------------------------------

/// What the daemon says when a stopped scan is resumed while something else
/// has the camera.
fn camera_taken() -> Option<namtor_client::types::ManagerError> {
    Some(namtor_client::types::ManagerError::CameraBusy(
        "a face login is using the camera".into(),
    ))
}

/// A stopped scan has given the camera up, and a face login can have taken
/// it by the time Resume is pressed. The daemon refuses the resume and keeps
/// the session. So does the app: the stopped page stays, says that the
/// camera is busy, and its Resume works as soon as the camera is free.
/// Nothing is cancelled and nothing has to be scanned again.
#[test]
fn a_resume_that_finds_the_camera_busy_keeps_the_stopped_page_and_can_be_repeated() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "busy.stopped");
        start_a_scan(&rc, &root, "Alice");
        common::press(&root, "_Stop and review");
        common::wait_for_text(&top_page(&rc), "Enrollment stopped");
        bus.set_failure("Manager3.ResumeEnrollment", camera_taken());

        common::press(&top_page(&rc), "Resume _Scan");

        common::wait_for_text(&top_page(&rc), "Camera is busy");
        let page = top_page(&rc);
        let text = common::text_of(&page);
        assert_eq!(page_on_top(&rc), "Enroll Face");
        assert!(
            text.contains("Enrollment stopped"),
            "still the stopped page:\n{text}"
        );
        assert!(
            !text.contains("Enrollment failed") && !text.contains("_Try Again"),
            "the scan has not failed:\n{text}"
        );
        for still_there in ["_Review Enrollment", "Resume _Scan", "Cancel"] {
            assert!(
                common::button_labelled(&page, still_there).is_some(),
                "{still_there:?} is still offered:\n{text}"
            );
        }
        assert!(
            common::has_accessible_role(&page, gtk4::AccessibleRole::Alert),
            "the reason is announced"
        );
        assert_eq!(bus.calls("Manager3.ResumeEnrollment"), 1);
        assert_eq!(
            bus.calls("Manager3.CancelEnrollment"),
            0,
            "the session was torn down over a busy camera"
        );
        // And nothing polls a scan that is still stopped.
        let polls = bus.calls("Manager3.PollProgress");
        common::pump_for(Duration::from_millis(700));
        assert_eq!(bus.calls("Manager3.PollProgress"), polls);

        // Pressed again while it is still busy: the same, and still nothing
        // is lost.
        common::press(&top_page(&rc), "Resume _Scan");
        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Manager3.ResumeEnrollment")
                == 2),
            "Resume can be pressed again"
        );
        common::wait_for_text(&top_page(&rc), "Camera is busy");
        assert_eq!(bus.calls("Manager3.CancelEnrollment"), 0);

        // The camera is free: the same button, and the scan goes on.
        bus.set_failure("Manager3.ResumeEnrollment", None);
        common::press(&top_page(&rc), "Resume _Scan");
        assert!(
            common::pump_until(common::SETTLE, || {
                common::button_labelled(&top_page(&rc), "_Stop and review").is_some()
            }),
            "the capture page did not come back:\n{}",
            common::text_of(&top_page(&rc))
        );
        assert!(
            !common::text_of(&top_page(&rc)).contains("Camera is busy"),
            "a camera that is no longer busy is still said to be"
        );
        // And when it is stopped again, the old complaint is not back.
        common::press(&root, "_Stop and review");
        common::wait_for_text(&top_page(&rc), "Enrollment stopped");
        assert!(
            !common::text_of(&top_page(&rc)).contains("Camera is busy"),
            "{}",
            common::text_of(&top_page(&rc))
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// The same from the Review page. Its "Resume Capture" leads to the stopped
/// page, which is on top and says why the scan did not go on — not to a
/// Review page left over a reason nobody can see. From there the scan can
/// be resumed, or reviewed again and saved.
#[test]
fn a_resume_from_the_review_that_finds_the_camera_busy_shows_the_stopped_page() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "busy.review");
        start_a_scan(&rc, &root, "Alice");
        stop_and_review(&rc, &root);
        bus.set_failure("Manager3.ResumeEnrollment", camera_taken());

        common::press(&root, "_Resume Capture");

        assert!(
            common::pump_until(common::SETTLE, || {
                page_on_top(&rc) == "Enroll Face"
                    && common::text_of(&top_page(&rc)).contains("Camera is busy")
            }),
            "on top is {:?}, which says:\n{}",
            page_on_top(&rc),
            common::text_of(&top_page(&rc))
        );
        let page = top_page(&rc);
        assert!(common::text_of(&page).contains("Enrollment stopped"));
        assert!(common::button_labelled(&page, "Resume _Scan").is_some());
        let stack = rc.borrow().shell_for_test().navigation_view().clone();
        assert_eq!(
            stack.navigation_stack().n_items(),
            2,
            "the Review page is off the stack, not under or over anything"
        );
        assert_eq!(bus.calls("Manager3.CancelEnrollment"), 0);

        // Reviewed again and saved, with the camera still busy: saving needs
        // no camera.
        stop_and_review_from_stopped(&rc, &root);
        common::press(&root, "_Save Profile");
        assert!(
            common::pump_until(common::SETTLE, || page_on_top(&rc) == "Nam-tor"),
            "on top is {:?}",
            page_on_top(&rc)
        );
        common::wait_for_text(&root, "Alice");
        assert!(
            !common::text_of(&root).contains("Camera is busy"),
            "the complaint followed the profile to the Profiles page:\n{}",
            common::text_of(&root)
        );
    });
}

/// Review, from the stopped page: leaves the app on the Review page.
fn stop_and_review_from_stopped(rc: &namtor_ui::app::ControllerRc, root: &gtk4::Widget) {
    common::press(root, "_Review Enrollment");
    assert!(
        common::pump_until(common::SETTLE, || page_on_top(rc) == "Review"),
        "the Review page never came up, on top is {:?}",
        page_on_top(rc)
    );
}

// ---------------------------------------------------------------------------
// Issue #45: the window while the daemon takes its time, or does not answer
// ---------------------------------------------------------------------------

/// Stopping a scan waits for the capture worker. While the daemon is busy
/// with it the window must stay alive, nothing may be sent after it to wait
/// in the daemon's queue — not the poll, not the preview, not a second press
/// — and the controls are visibly off until it is over.
#[test]
fn a_slow_stop_does_not_freeze_the_window_or_queue_anything_behind_it() {
    /// How long the fake takes to stop the capture.
    const SLOW: Duration = Duration::from_millis(1200);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "slow.stop");
        start_a_scan(&rc, &root, "Alice");
        assert!(
            common::pump_until(common::SETTLE, || {
                bus.calls("Manager3.PollProgress") >= 1 && bus.calls("Preview1.GetFrame") >= 1
            }),
            "the scan is being polled and previewed"
        );
        bus.set_delay("Manager3.StopEnrollment", SLOW);

        let turns = common::LoopTurns::start();
        let pressed = std::time::Instant::now();
        common::press(&root, "_Stop and review");
        let handler_took = pressed.elapsed();
        assert!(
            handler_took < SLOW / 4,
            "the click handler waited for the daemon: {handler_took:?}"
        );
        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Manager3.StopEnrollment") == 1),
            "the daemon was asked to stop"
        );
        // Whatever was on its way when Stop was pressed has arrived by now.
        let polls = bus.calls("Manager3.PollProgress");
        let frames = bus.calls("Preview1.GetFrame");

        // While the daemon is busy: a second press does nothing, and the
        // controls go off.
        common::pump_for(Duration::from_millis(400));
        assert!(
            rc.borrow().shell_for_test().is_busy(),
            "the controls are still on while the daemon is waited for"
        );
        let cancel = common::button_labelled(&top_page(&rc), "Cancel").expect("Cancel");
        assert!(!cancel.is_sensitive(), "Cancel can be pressed meanwhile");
        // A press that gets through anyway (a key already on its way) is
        // dropped too.
        cancel.emit_clicked();
        common::pump_for(Duration::from_millis(300));
        assert_eq!(page_on_top(&rc), "Enroll Face");

        common::wait_for_text(&top_page(&rc), "Enrollment stopped");
        let took = pressed.elapsed();
        assert!(took >= SLOW, "the fake took its time: {took:?}");
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(SLOW),
            "the main loop turned {} times in {took:?} while the scan was stopped",
            turns.so_far()
        );
        // Time for anything that was waiting behind the stop to arrive.
        common::pump_for(Duration::from_millis(250));
        assert_eq!(
            bus.calls("Manager3.PollProgress"),
            polls,
            "a poll was sent after the stop, to wait behind it"
        );
        assert_eq!(
            bus.calls("Preview1.GetFrame"),
            frames,
            "a preview fetch was sent after the stop, to wait behind it"
        );
        assert_eq!(
            bus.calls("Manager3.CancelEnrollment"),
            0,
            "the press during the stop was acted on"
        );
        assert!(
            !rc.borrow().shell_for_test().is_busy(),
            "the controls are back when the daemon has answered"
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// A quick action never greys the page: that would be a flicker on every
/// click.
#[test]
fn a_quick_action_never_takes_the_controls_away() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "quick");
        start_a_scan(&rc, &root, "Alice");

        let went_busy = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = std::rc::Rc::clone(&went_busy);
        let nav = rc.borrow().shell_for_test().navigation_view().clone();
        let watch = nav.connect_sensitive_notify(move |nav| {
            if !nav.is_sensitive() {
                seen.set(true);
            }
        });
        common::press(&root, "_Stop and review");
        common::wait_for_text(&top_page(&rc), "Enrollment stopped");
        common::pump_for(Duration::from_millis(400));
        nav.disconnect(watch);

        assert!(
            !went_busy.get(),
            "the page was greyed for a call that took no time"
        );
    });
}

/// A daemon that stops answering in the middle of a scan. The poll is asked
/// once and not again while it is out; when it has been out for longer than
/// the app is willing to wait, the scan is failed and the page says the
/// daemon is the reason. The window is alive throughout.
#[test]
fn a_scan_whose_poll_is_never_answered_fails_and_does_not_pile_up_polls() {
    use namtor_ui::app::Patience;

    const WAIT: Duration = Duration::from_millis(600);
    const SILENCE: Duration = Duration::from_millis(2500);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "silent");
        rc.borrow_mut().set_patience_for_test(Patience {
            poll_answer: WAIT,
            ..Patience::default()
        });
        bus.set_delay("Manager3.PollProgress", SILENCE);
        let turns = common::LoopTurns::start();
        let started = std::time::Instant::now();
        start_a_scan(&rc, &root, "Alice");

        common::wait_for_text(&top_page(&rc), "Enrollment failed");
        let gave_up_after = started.elapsed();
        assert!(
            gave_up_after < SILENCE,
            "the page waited for the daemon after all: {gave_up_after:?}"
        );
        let text = common::text_of(&top_page(&rc));
        assert!(text.contains("Daemon unavailable"), "{text}");
        assert!(
            text.contains("stopped answering"),
            "the page says what happened:\n{text}"
        );
        assert_eq!(
            bus.calls("Manager3.PollProgress"),
            1,
            "polls were sent to wait behind the one that was not answered"
        );
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(WAIT),
            "the main loop turned {} times in {gave_up_after:?}",
            turns.so_far()
        );

        // The late answer changes nothing.
        common::pump_for(SILENCE);
        assert!(common::text_of(&top_page(&rc)).contains("Enrollment failed"));
        assert_eq!(
            bus.calls("Manager3.PollProgress"),
            1,
            "nothing polls a failed scan"
        );

        // Try Again drops the session the daemon still has, or the daemon
        // would refuse to start the next one beside it.
        bus.set_delay("Manager3.PollProgress", Duration::ZERO);
        common::press(&top_page(&rc), "_Try Again");
        assert!(
            common::pump_until(common::SETTLE, || {
                common::button_labelled(&top_page(&rc), "_Start Enrollment").is_some()
            }),
            "Try Again leads back to the name entry:\n{}",
            common::text_of(&top_page(&rc))
        );
        assert_eq!(
            bus.calls("Manager3.CancelEnrollment"),
            1,
            "the daemon was told to drop the session"
        );
    });
}

/// Back, while the daemon is still starting the scan. The page is gone, so
/// the scan that then starts has nobody to watch it: it is given up as soon
/// as there is something to give up.
#[test]
fn leaving_the_page_while_the_scan_is_starting_gives_the_scan_up() {
    const SLOW: Duration = Duration::from_millis(700);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let (rc, root) = open_app(&bus, "back.starting");
        bus.set_delay("Manager3.StartEnrollment", SLOW);
        common::press(&root, "_Enroll Face");
        assert!(
            common::pump_until(common::SETTLE, || {
                common::first_widget_of_type::<libadwaita::EntryRow>(&root).is_some()
            }),
            "the name entry"
        );
        common::first_widget_of_type::<libadwaita::EntryRow>(&root)
            .expect("the name entry")
            .set_text("Alice");
        common::press(&root, "_Start Enrollment");
        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Manager3.StartEnrollment")
                == 1),
            "the daemon was asked to start"
        );

        // Back, as the header's arrow or Escape does it.
        rc.borrow().shell_for_test().navigation_view().pop();

        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Manager3.CancelEnrollment")
                == 1),
            "the scan that started after the page was left is still running"
        );
        common::pump_for(Duration::from_millis(300));
        assert_eq!(page_on_top(&rc), "Nam-tor");
        let polls = bus.calls("Manager3.PollProgress");
        common::pump_for(Duration::from_millis(700));
        assert_eq!(
            bus.calls("Manager3.PollProgress"),
            polls,
            "nothing polls it"
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}
