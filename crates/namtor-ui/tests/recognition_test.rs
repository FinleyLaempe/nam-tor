// SPDX-License-Identifier: GPL-3.0-only
//! "Test recognition" on the Profiles page (issue #51).
//!
//! The owner wants to see how well recognition works on their own machine.
//! These tests cover what can go wrong on this side of the bus: the action
//! is offered when there is nothing to test, the window freezes for the
//! seconds a test takes, an outcome is shown as a different one, or the
//! number is called something it is not.

mod common;

use gtk4::prelude::*;
use namtor_ui::client::{
    LivenessCheck, ManagerError, ManagerResult, RecognitionReport, RecognitionVerdict,
};
use namtor_ui::components::recognition_test::{summarize, RecognitionTestView, Tone};

fn report(
    verdict: RecognitionVerdict,
    similarity: u32,
    liveness: LivenessCheck,
) -> RecognitionReport {
    RecognitionReport {
        verdict,
        similarity_percent: similarity,
        accept_from_percent: 36,
        liveness,
    }
}

fn recognised() -> ManagerResult<RecognitionReport> {
    Ok(report(RecognitionVerdict::Match, 71, LivenessCheck::Passed))
}

fn not_recognised() -> ManagerResult<RecognitionReport> {
    Ok(report(
        RecognitionVerdict::NoMatch,
        22,
        LivenessCheck::Passed,
    ))
}

fn not_live() -> ManagerResult<RecognitionReport> {
    Ok(report(
        RecognitionVerdict::NoMatch,
        0,
        LivenessCheck::Failed,
    ))
}

fn no_face() -> ManagerResult<RecognitionReport> {
    Ok(report(
        RecognitionVerdict::NoFace,
        0,
        LivenessCheck::NotChecked,
    ))
}

fn no_profile() -> ManagerResult<RecognitionReport> {
    Ok(report(
        RecognitionVerdict::NoProfile,
        0,
        LivenessCheck::NotChecked,
    ))
}

fn camera_busy() -> ManagerResult<RecognitionReport> {
    Err(ManagerError::CameraBusy("the camera is in use".into()))
}

/// Every outcome a test can have, with a name for the assertion messages.
fn every_outcome() -> Vec<(&'static str, ManagerResult<RecognitionReport>)> {
    vec![
        ("recognised", recognised()),
        ("not recognised", not_recognised()),
        ("not live", not_live()),
        (
            "no comparison",
            Ok(report(
                RecognitionVerdict::NoMatch,
                0,
                LivenessCheck::NotChecked,
            )),
        ),
        ("no face", no_face()),
        ("no profile", no_profile()),
        ("camera busy", camera_busy()),
        (
            "locked",
            Err(ManagerError::Challenge("org.namtor.manage".into())),
        ),
        (
            "refused",
            Err(ManagerError::Denied("recognition test".into())),
        ),
        (
            "old daemon",
            Err(ManagerError::IncompatibleVersion(
                "the daemon does not export org.namtor.Test1".into(),
            )),
        ),
        (
            "daemon gone",
            Err(ManagerError::DaemonUnavailable("no reply".into())),
        ),
        (
            "no frames",
            Err(ManagerError::State(
                "the camera delivered no usable frames".into(),
            )),
        ),
    ]
}

// ---------------------------------------------------------------------------
// The sentence for each outcome
// ---------------------------------------------------------------------------

#[test]
fn a_match_says_recognised_with_both_numbers_and_the_liveness_check() {
    let said = summarize(&recognised());
    assert_eq!(said.headline, "Recognised");
    assert_eq!(
        said.detail,
        "Similarity 71 % (accepted from 36 %) · Liveness check passed"
    );
    assert_eq!(said.tone, Tone::Recognised);
}

#[test]
fn a_face_that_is_not_similar_enough_says_how_far_off_it_was() {
    let said = summarize(&not_recognised());
    assert_eq!(said.headline, "Not recognised");
    assert_eq!(
        said.detail,
        "Similarity 22 % (accepted from 36 %) · Liveness check passed"
    );
    assert_eq!(said.tone, Tone::NotRecognised);
}

/// A failed liveness check comes with no comparison. The page must not turn
/// the zero on the wire into "Similarity 0 %", which would be a statement
/// about a comparison that was never made.
#[test]
fn a_failed_liveness_check_is_said_without_a_similarity() {
    let said = summarize(&not_live());
    assert_eq!(said.headline, "Not recognised");
    assert!(
        said.detail.contains("liveness check failed"),
        "{}",
        said.detail
    );
    assert!(!said.detail.contains('%'), "{}", said.detail);
    assert!(!said.detail.contains("imilarity"), "{}", said.detail);
}

#[test]
fn no_face_no_profile_and_a_busy_camera_each_say_what_they_are() {
    assert_eq!(summarize(&no_face()).headline, "No face found");
    assert_eq!(
        summarize(&no_profile()).headline,
        "No profile to compare with"
    );
    assert_eq!(summarize(&camera_busy()).headline, "Camera is busy");
    for (name, outcome) in [
        ("no face", no_face()),
        ("no profile", no_profile()),
        ("camera busy", camera_busy()),
    ] {
        let said = summarize(&outcome);
        assert_eq!(said.tone, Tone::Inconclusive, "{name}");
        assert!(!said.detail.contains('%'), "{name}: {}", said.detail);
        assert!(!said.detail.is_empty(), "{name} says what to do");
    }
}

/// A test that could not be run says so, and never borrows the wording of a
/// verdict.
#[test]
fn a_test_that_could_not_run_is_not_shown_as_a_verdict() {
    for (name, outcome) in every_outcome() {
        if outcome.is_ok() || matches!(outcome, Err(ManagerError::CameraBusy(_))) {
            continue;
        }
        let said = summarize(&outcome);
        assert_eq!(said.tone, Tone::Failed, "{name}");
        assert!(
            !said.headline.contains("ecognised"),
            "{name}: {}",
            said.headline
        );
        assert!(!said.detail.is_empty(), "{name}");
    }

    // The daemon's own account of a failure is kept, where it gave one.
    let no_frames = summarize(&Err(ManagerError::State(
        "the camera delivered no usable frames".into(),
    )));
    assert!(
        no_frames
            .detail
            .contains("the camera delivered no usable frames"),
        "{}",
        no_frames.detail
    );
}

/// The number is a similarity. It is not how sure anybody is, and the app
/// must not say so in any outcome, in the running state or in the text that
/// is always on the page.
#[test]
fn the_number_is_called_a_similarity_and_nothing_else() {
    let mut said: Vec<String> = Vec::new();
    for (_, outcome) in every_outcome() {
        let summary = summarize(&outcome);
        said.push(summary.headline);
        said.push(summary.detail);
    }
    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let mut on_page = common::collect_widget_text(view.group().upcast_ref());
        view.show_running();
        on_page.extend(common::collect_widget_text(view.group().upcast_ref()));
        for (name, text) in on_page.iter().enumerate() {
            assert_no_wrong_word(&name.to_string(), text);
        }
    });

    assert!(
        said.iter().any(|s| s.contains("Similarity")),
        "the number is named: {said:?}"
    );
    for text in &said {
        assert_no_wrong_word("summary", text);
    }
}

fn assert_no_wrong_word(context: &str, text: &str) {
    let lower = text.to_lowercase();
    for wrong in [
        "probab",
        "accura",
        "confiden",
        "certain",
        "likel",
        "chance",
        "sure",
        "score",
        "threshold",
    ] {
        assert!(
            !lower.contains(wrong),
            "{context}: {text:?} says {wrong:?}; the number is a similarity"
        );
    }
}

// ---------------------------------------------------------------------------
// The group on the page
// ---------------------------------------------------------------------------

fn the_button(root: &gtk4::Widget) -> Option<gtk4::Button> {
    let mut found: Option<gtk4::Button> = None;
    common::for_each_button(root, &mut |b| {
        if found.is_none() && b.label().as_deref() == Some("_Test") {
            found = Some(b.clone());
        }
    });
    found
}

fn text_of(root: &gtk4::Widget) -> String {
    common::collect_widget_text(root).join("\n")
}

#[test]
fn the_group_has_a_named_button_and_no_result_before_a_test() {
    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();

        let button = the_button(&root).expect("a Test button");
        assert!(button.is_sensitive());
        assert!(button.uses_underline(), "reachable by its mnemonic");
        assert!(
            gtk4::test_accessible_has_property(&button, gtk4::AccessibleProperty::Label),
            "a screen reader must be told what the button does"
        );
        assert!(
            gtk4::test_accessible_has_property(&button, gtk4::AccessibleProperty::Description),
            "and what happens when it is pressed"
        );
        assert!(!view.is_running());
        assert!(!view.has_result(), "nothing to show before the first test");
        assert!(
            text_of(&root).contains("Test recognition"),
            "{}",
            text_of(&root)
        );
    });
}

/// A test takes seconds. While it runs the page says so, and the button
/// cannot start a second one.
#[test]
fn while_a_test_runs_the_group_says_so_and_the_button_is_off() {
    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();

        view.show_running();

        assert!(view.is_running());
        assert!(!the_button(&root).expect("button").is_sensitive());
        let spinner = common::first_widget_of_type::<gtk4::Spinner>(&root).expect("a spinner");
        assert!(spinner.is_visible() && spinner.is_spinning());
        assert!(
            text_of(&root).contains("Looking for your face"),
            "{}",
            text_of(&root)
        );
    });
}

#[test]
fn each_outcome_is_rendered_with_its_own_text() {
    common::run_gtk_test(|| {
        for (name, outcome) in every_outcome() {
            let view = RecognitionTestView::new();
            let root: gtk4::Widget = view.group().clone().upcast();
            view.show_running();

            view.show_result(&outcome);

            let expected = summarize(&outcome);
            assert!(!expected.headline.is_empty(), "{name}");
            assert!(!expected.detail.is_empty(), "{name}");
            let text = text_of(&root);
            assert!(
                text.contains(&expected.headline),
                "{name}: headline missing in\n{text}"
            );
            assert!(
                text.contains(&expected.detail),
                "{name}: detail missing in\n{text}"
            );
            assert!(view.has_result(), "{name}");
            assert!(!view.is_running(), "{name}: the test is over");
            assert!(
                the_button(&root).expect("button").is_sensitive(),
                "{name}: another test can be started"
            );
            let spinner = common::first_widget_of_type::<gtk4::Spinner>(&root).expect("spinner");
            assert!(!spinner.is_spinning(), "{name}");
            assert!(
                !text.contains("Looking for your face"),
                "{name}: the running text is gone\n{text}"
            );
        }
    });
}

/// The result is the thing the person is waiting for: a screen reader has
/// to be told it without the person hunting for it.
#[test]
fn the_result_is_announced_to_assistive_technology() {
    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();
        view.show_result(&recognised());

        assert!(
            common::has_accessible_role(&root, gtk4::AccessibleRole::Status),
            "the result row is a status region"
        );
    });
}

#[test]
fn resetting_takes_the_last_result_away() {
    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();
        view.show_result(&recognised());
        assert!(text_of(&root).contains("Recognised"));

        view.reset();

        assert!(!view.has_result());
        assert!(!view.is_running());
        assert!(the_button(&root).expect("button").is_sensitive());
    });
}

#[test]
fn pressing_the_button_runs_the_callback_once_per_press() {
    use std::cell::Cell;
    use std::rc::Rc;

    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();
        let pressed = Rc::new(Cell::new(0u32));

        let counter = Rc::clone(&pressed);
        view.set_on_test(move || counter.set(counter.get() + 1));
        the_button(&root).expect("button").emit_clicked();
        assert_eq!(pressed.get(), 1);

        // The page is re-rendered and hands the group a new callback: the
        // old one must be replaced, not added to.
        let counter = Rc::clone(&pressed);
        view.set_on_test(move || counter.set(counter.get() + 10));
        the_button(&root).expect("button").emit_clicked();
        assert_eq!(pressed.get(), 11, "one callback, the newest");
    });
}

// ---------------------------------------------------------------------------
// The app: where the group is, and that a test does not freeze the window
// ---------------------------------------------------------------------------

/// Run the GTK main loop for `time`, or until `done` holds.
fn pump_until(time: std::time::Duration, done: impl Fn() -> bool) -> bool {
    let context = gtk4::glib::MainContext::default();
    let deadline = std::time::Instant::now() + time;
    while std::time::Instant::now() < deadline {
        while context.iteration(false) {}
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    done()
}

const UID: u32 = 1000;

fn enrol(bus: &namtor_client::fake_bus::FakeBus, name: &str) -> String {
    use namtor_ui::ManagerClient;
    let session = bus.client.start_enrollment(UID, name).expect("start");
    bus.client.commit_profile(&session).expect("commit")
}

/// With nothing enrolled there is nothing to test, and a button that can
/// only answer "no profile" is noise.
#[test]
fn the_profiles_page_offers_the_test_only_when_there_is_a_profile() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::app::AppController;
    use namtor_ui::ManagerClient;

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let observer = bus.observer();
        let again = bus.observer();
        let app = libadwaita::Application::builder()
            .application_id("org.namtor.test.recognition.offered")
            .build();
        let _guard = app.hold();

        // No profile: no group, no button.
        let rc = AppController::new_online_for_test(&app, bus.observer());
        let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
        assert!(the_button(&root).is_none(), "nothing to test yet");
        assert!(!text_of(&root).contains("Test recognition"));

        // A profile appears (and the page is rendered again): the test is
        // offered, below the list and the action that adds a profile.
        let id = enrol(&bus, "Alice");
        rc.borrow_mut().apply_connect_result(&rc, Ok(observer));
        let text = text_of(&root);
        assert!(the_button(&root).is_some(), "a profile can be tested");
        let list = text.find("Enrolled Profiles").expect("the list");
        let add = text.find("Add a profile").expect("the add group");
        let test = text.find("Test recognition").expect("the test group");
        assert!(list < add && add < test, "order on the page:\n{text}");

        // The last profile goes: so does the test.
        bus.client
            .delete_profile(UID, &namtor_ui::ProfileId(id))
            .expect("delete");
        rc.borrow_mut().apply_connect_result(&rc, Ok(again));
        assert!(the_button(&root).is_none(), "nothing left to test");
        assert!(!text_of(&root).contains("Test recognition"));
    });
}

/// The whole path, against a real D-Bus connection: pressing Test returns at
/// once, the page says a test is running, the main loop keeps turning for as
/// long as the daemon takes, and then the result is on the page.
///
/// A blocking call here would freeze the window for the length of a face
/// scan, which is what the profile save used to do.
#[test]
fn a_test_does_not_freeze_the_window_and_ends_with_its_result() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::app::AppController;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    /// How long the fake daemon looks at the camera.
    const SCAN: Duration = Duration::from_millis(700);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Alice");
        bus.set_recognition_delay(SCAN);
        let requests = bus.recognition_requests();
        let app = libadwaita::Application::builder()
            .application_id("org.namtor.test.recognition.responsive")
            .build();
        let _guard = app.hold();
        let rc = AppController::new_online_for_test(&app, bus.observer());
        let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
        let button = the_button(&root).expect("the Test button");

        // Something else the main loop has to keep doing meanwhile.
        let ticks = Rc::new(Cell::new(0u32));
        let ticking = Rc::clone(&ticks);
        let tick_source = gtk4::glib::timeout_add_local(Duration::from_millis(10), move || {
            ticking.set(ticking.get() + 1);
            gtk4::glib::ControlFlow::Continue
        });

        let pressed = Instant::now();
        button.emit_clicked();
        let handler_took = pressed.elapsed();

        assert!(
            handler_took < SCAN / 2,
            "the click handler waited for the test: {handler_took:?}"
        );
        assert!(
            rc.try_borrow_mut().is_ok(),
            "the controller is not left borrowed while the test runs"
        );
        assert!(!button.is_sensitive(), "no second test meanwhile");
        assert!(
            text_of(&root).contains("Looking for your face"),
            "the page says a test is running:\n{}",
            text_of(&root)
        );

        // A second press while one is running starts nothing.
        button.emit_clicked();

        let shown = pump_until(Duration::from_secs(10), || {
            text_of(&root).contains("Recognised")
        });
        let took = pressed.elapsed();
        let ticked = ticks.get();
        tick_source.remove();

        assert!(shown, "the result never arrived:\n{}", text_of(&root));
        assert!(took >= SCAN, "the fake took its time: {took:?}");
        // 70 ticks were due while the fake slept. A frozen loop has none.
        assert!(
            ticked >= 20,
            "the main loop turned only {ticked} times in {took:?} while the test ran"
        );
        let text = text_of(&root);
        assert!(
            text.contains("Similarity 71 % (accepted from 36 %)"),
            "{text}"
        );
        assert!(text.contains("Liveness check passed"), "{text}");
        assert!(!text.contains("Looking for your face"), "{text}");
        assert!(button.is_sensitive(), "ready for another test");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "one press that counted, one test"
        );
    });
}

/// What the daemon answers is what the page shows, for a refusal as for a
/// verdict.
#[test]
fn the_app_shows_what_the_daemon_answered() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::app::AppController;
    use std::time::Duration;

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Alice");
        let app = libadwaita::Application::builder()
            .application_id("org.namtor.test.recognition.outcomes")
            .build();
        let _guard = app.hold();
        let rc = AppController::new_online_for_test(&app, bus.observer());
        let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
        let button = the_button(&root).expect("the Test button");

        for (name, outcome) in [
            ("not recognised", not_recognised()),
            ("not live", not_live()),
            ("no face", no_face()),
            ("camera busy", camera_busy()),
            ("recognised", recognised()),
        ] {
            let expected = summarize(&outcome);
            bus.set_recognition(outcome);

            button.emit_clicked();

            assert!(
                pump_until(Duration::from_secs(10), || {
                    let text = text_of(&root);
                    text.contains(&expected.headline) && text.contains(&expected.detail)
                }),
                "{name}: expected {expected:?}, the page says:\n{}",
                text_of(&root)
            );
            assert!(
                pump_until(Duration::from_secs(2), || button.is_sensitive()),
                "{name}: the button comes back"
            );
        }
        assert!(rc.try_borrow_mut().is_ok());
    });
}

// ---------------------------------------------------------------------------
// A test the daemon never answers
// ---------------------------------------------------------------------------

/// The page has a way to say that a test did not finish, and it is not a
/// verdict and not "the daemon said".
#[test]
fn a_test_that_did_not_finish_is_said_as_that() {
    use namtor_ui::components::recognition_test::unfinished;

    let said = unfinished();
    assert_eq!(said.headline, "The test did not finish");
    assert_eq!(said.tone, Tone::Failed);
    assert!(!said.detail.is_empty(), "and what to do about it");
    assert!(!said.headline.contains("ecognised"));
    assert_no_wrong_word("unfinished", &said.headline);
    assert_no_wrong_word("unfinished", &said.detail);

    common::run_gtk_test(|| {
        let view = RecognitionTestView::new();
        let root: gtk4::Widget = view.group().clone().upcast();
        view.show_running();

        view.show_unfinished();

        let text = text_of(&root);
        assert!(text.contains("The test did not finish"), "{text}");
        assert!(!text.contains("Looking for your face"), "{text}");
        assert!(!view.is_running(), "the wait is over");
        assert!(view.has_result());
        assert!(
            the_button(&root).expect("button").is_sensitive(),
            "another test can be started"
        );
        let spinner = common::first_widget_of_type::<gtk4::Spinner>(&root).expect("spinner");
        assert!(!spinner.is_spinning());
    });
}

/// The daemon ends a recognition test itself after about five seconds, but
/// one whose camera has stopped delivering frames may never be answered, and
/// the page said "Looking for your face…" for as long. The app keeps its own
/// time: after it, the page says the test did not finish and the button is
/// back. What the daemon answers after that is not shown — not as this
/// test's result, and not as the next one's.
#[test]
fn a_test_the_daemon_does_not_answer_ends_here_and_its_late_answer_is_dropped() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::app::{AppController, Patience};
    use std::time::{Duration, Instant};

    /// How long the app waits in this test, and how long the fake takes.
    const WAIT: Duration = Duration::from_millis(300);
    const ANSWER: Duration = Duration::from_millis(1500);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Alice");
        bus.set_recognition_delay(ANSWER);
        let app = libadwaita::Application::builder()
            .application_id("org.namtor.test.recognition.unanswered")
            .build();
        let _guard = app.hold();
        let rc = AppController::new_online_for_test(&app, bus.observer());
        rc.borrow_mut().set_patience_for_test(Patience {
            recognition_answer: WAIT,
            ..Patience::default()
        });
        let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
        let button = the_button(&root).expect("the Test button");

        let pressed = Instant::now();
        button.emit_clicked();
        assert!(text_of(&root).contains("Looking for your face"));

        assert!(
            pump_until(ANSWER - Duration::from_millis(300), || {
                text_of(&root).contains("The test did not finish")
            }),
            "after {:?} the page still says:\n{}",
            pressed.elapsed(),
            text_of(&root)
        );
        let gave_up_after = pressed.elapsed();
        assert!(gave_up_after >= WAIT, "gave up early: {gave_up_after:?}");
        assert!(
            gave_up_after < ANSWER,
            "the page waited for the daemon after all: {gave_up_after:?}"
        );
        assert!(button.is_sensitive(), "the button is back");
        assert!(!text_of(&root).contains("Looking for your face"));

        // The next test is started while the answer to the first is still
        // on its way. It is the fake's "recognised"; the next one will find
        // a face that is not, and takes long enough over it that the first
        // answer is in well before the second.
        bus.set_recognition(not_recognised());
        bus.set_recognition_delay(Duration::from_millis(600));
        rc.borrow_mut().set_patience_for_test(Patience {
            recognition_answer: Duration::from_secs(10),
            ..Patience::default()
        });
        button.emit_clicked();
        assert!(text_of(&root).contains("Looking for your face"));

        // Until the second answer is on the page, the first must never be.
        let second = summarize(&not_recognised());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = text_of(&root);
            assert!(
                !text.contains("Similarity 71 %"),
                "the answer to the test that was given up is on the page:\n{text}"
            );
            if text.contains(&second.detail) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the second test never got its answer:\n{text}"
            );
            pump_until(Duration::from_millis(20), || false);
        }
        assert!(
            pressed.elapsed() >= ANSWER + Duration::from_millis(500),
            "the late answer was in long before the second: {:?}",
            pressed.elapsed()
        );
        assert!(text_of(&root).contains(&second.headline));
        assert!(button.is_sensitive());
        assert!(rc.try_borrow_mut().is_ok());
    });
}
