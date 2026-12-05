// SPDX-License-Identifier: GPL-3.0-only
//! Starting the settings app: connecting to the daemon, unlocking it, and
//! what the window shows meanwhile and afterwards (issues #45, #43, #58).
//!
//! The app used to connect and unlock on the GTK thread before it had shown
//! anything: no window until the password dialog was answered, a frozen one
//! during a retry, and for ever if the daemon did not answer. And it knew
//! two outcomes of an unlock, "refused" and "the daemon cannot be reached",
//! where the daemon has five.

mod common;

use gtk4::prelude::*;
use namtor_client::fake_bus::FakeBus;
use namtor_client::types::{ManagerError, ManagerResult};
use namtor_ui::app::{AppController, ControllerRc};
use namtor_ui::DbusManagerClient;

fn application(id: &str) -> libadwaita::Application {
    let app = libadwaita::Application::builder()
        .application_id(format!("org.namtor.test.connect.{id}"))
        .build();
    // Kept for the life of the test thread: the window belongs to it.
    std::mem::forget(app.hold());
    app
}

fn window_of(rc: &ControllerRc) -> gtk4::Widget {
    rc.borrow().shell_for_test().window().clone().upcast()
}

/// What the Profiles page says. The gate pages are put on all three
/// destinations; one is enough to read.
fn profiles_text(rc: &ControllerRc) -> String {
    let page: gtk4::Widget = rc
        .borrow()
        .shell_for_test()
        .profiles_page()
        .clone()
        .upcast();
    common::text_of(&page)
}

fn failed(err: ManagerError) -> ManagerResult<DbusManagerClient> {
    Err(err)
}

// ---------------------------------------------------------------------------
// Each outcome of an unlock has its own page
// ---------------------------------------------------------------------------

const NO_AGENT: &str = "no authentication agent is running in this session";
const NO_POLKIT: &str = "polkit could not be asked";
const NOT_ANSWERED: &str = "the password dialog was not answered in time";

/// Issue #58: nobody could be asked for the password. That is not the daemon
/// being unreachable, which is what the page said, and not a refusal either:
/// no dialog came up, so "enter an administrator password" is no help.
#[test]
fn an_unlock_nobody_could_be_asked_for_has_its_own_page() {
    common::run_gtk_test(|| {
        for (reason, said) in [
            (NO_AGENT, "No authentication agent is running"),
            (NO_POLKIT, "polkit"),
            (NOT_ANSWERED, "not answered in time"),
        ] {
            let rc = AppController::new_offline_for_test(&application("unavailable"));
            rc.borrow_mut()
                .apply_connect_result(&rc, failed(ManagerError::UnlockUnavailable(reason.into())));

            let text = profiles_text(&rc);
            assert!(
                !text.contains("Cannot reach"),
                "{reason}: the daemon was reached and answered:\n{text}"
            );
            assert!(
                text.contains("No password dialog could be shown"),
                "{reason}: the page says what happened:\n{text}"
            );
            assert!(text.contains(said), "{reason}: and why:\n{text}");
            assert!(
                !text.contains("enter an administrator password"),
                "{reason}: there is no dialog to enter one in:\n{text}"
            );
            assert!(
                text.contains("sudo namtor-cli"),
                "{reason}: the way that needs no dialog:\n{text}"
            );
        }
    });
}

/// What to do depends on what was missing: an agent has to be started, a
/// dialog that timed out only has to be answered next time.
#[test]
fn what_to_do_about_a_missing_dialog_depends_on_why_it_was_missing() {
    common::run_gtk_test(|| {
        let page_for = |reason: &str| {
            let rc = AppController::new_offline_for_test(&application("unavailable.steps"));
            rc.borrow_mut()
                .apply_connect_result(&rc, failed(ManagerError::UnlockUnavailable(reason.into())));
            profiles_text(&rc)
        };

        let no_agent = page_for(NO_AGENT);
        assert!(
            no_agent.contains("authentication agent has to be running"),
            "{no_agent}"
        );

        let not_answered = page_for(NOT_ANSWERED);
        assert!(
            not_answered.contains("answer the password dialog"),
            "{not_answered}"
        );
        assert!(
            !not_answered.contains("authentication agent has to be running"),
            "an agent was there, it showed the dialog:\n{not_answered}"
        );

        // A reason this build has no words for is shown as the daemon said
        // it.
        let other = page_for("the moon is in the wrong phase");
        assert!(other.contains("the moon is in the wrong phase"), "{other}");
    });
}

/// Refused at once because a request is already waiting for its dialog, or
/// because too many are: the daemon is there, nobody said no, and there is a
/// dialog somewhere to look for.
#[test]
fn an_unlock_refused_because_one_is_waiting_says_so() {
    common::run_gtk_test(|| {
        let rc = AppController::new_offline_for_test(&application("waiting"));
        rc.borrow_mut().apply_connect_result(
            &rc,
            failed(ManagerError::State(
                "an unlock request of this connection is already waiting for its answer".into(),
            )),
        );

        let text = profiles_text(&rc);
        assert!(!text.contains("Cannot reach"), "{text}");
        assert!(
            text.contains("already waiting"),
            "the page says a request is waiting:\n{text}"
        );
        assert!(
            common::button_labelled(&window_of(&rc), "_Try Again").is_some(),
            "and offers to ask again:\n{text}"
        );
    });
}

/// Issue #60: a daemon older than the app has no unlock interface. It is
/// running and it answered; what helps is restarting it, not looking for it.
#[test]
fn a_daemon_of_another_version_is_explained_not_called_unreachable() {
    common::run_gtk_test(|| {
        let rc = AppController::new_offline_for_test(&application("version"));
        rc.borrow_mut().apply_connect_result(
            &rc,
            failed(ManagerError::IncompatibleVersion(
                "the daemon does not export org.namtor.Access1".into(),
            )),
        );

        let text = profiles_text(&rc);
        assert!(!text.contains("Cannot reach"), "{text}");
        assert!(
            text.contains("different versions"),
            "the page names the condition:\n{text}"
        );
        assert!(
            text.contains("systemctl restart namtor-daemon"),
            "and the remedy:\n{text}"
        );
        assert!(
            text.contains("org.namtor.Access1"),
            "the technical detail is kept for whoever needs it:\n{text}"
        );
        assert!(common::button_labelled(&window_of(&rc), "_Retry").is_some());
    });
}

/// The two pages there were stay what they were.
#[test]
fn a_refusal_and_an_unreachable_daemon_keep_their_pages() {
    common::run_gtk_test(|| {
        let rc = AppController::new_offline_for_test(&application("refused"));
        rc.borrow_mut().apply_connect_result(
            &rc,
            failed(ManagerError::Denied("org.namtor.manage".into())),
        );
        let text = profiles_text(&rc);
        assert!(text.contains("Locked"), "{text}");
        assert!(text.contains("enter an administrator password"), "{text}");
        assert!(common::button_labelled(&window_of(&rc), "_Unlock").is_some());

        let rc = AppController::new_offline_for_test(&application("gone"));
        rc.borrow_mut().apply_connect_result(
            &rc,
            failed(ManagerError::DaemonUnavailable("no reply".into())),
        );
        let text = profiles_text(&rc);
        assert!(text.contains("Cannot reach the Nam-tor daemon"), "{text}");
        assert!(common::button_labelled(&window_of(&rc), "_Retry").is_some());
    });
}

/// The fake bus is only here to make sure the helpers above are not the
/// reason a test passes: an app that is online has none of the gate pages.
#[test]
fn an_app_that_is_online_shows_none_of_them() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = AppController::new_online_for_test(&application("online"), bus.observer());
        let text = profiles_text(&rc);
        for gate in [
            "Cannot reach",
            "Locked",
            "No password dialog could be shown",
            "different versions",
        ] {
            assert!(!text.contains(gate), "{gate:?} on a working app:\n{text}");
        }
    });
}

/// What every gate page has in common, on all three destinations: a page for
/// something under way has a spinner that turns and nothing to press; every
/// other one has exactly one button, named for a screen reader and reachable
/// by its mnemonic.
#[test]
fn a_gate_page_has_a_spinner_or_exactly_one_named_button() {
    use namtor_ui::shell::Shell;

    common::run_gtk_test(|| {
        type Show = fn(&mut Shell);
        let under_way: [(&str, Show); 2] = [
            ("Connecting…", |s| s.show_connecting()),
            ("Waiting for authentication…", |s| s.show_authenticating()),
        ];
        let with_a_button: [(&str, Show); 6] = [
            ("Locked", |s| s.show_locked(|| {})),
            ("This window is locked again", |s| {
                s.show_locked_again(|| {})
            }),
            ("No password dialog could be shown", |s| {
                s.show_unlock_unavailable(NO_AGENT, || {})
            }),
            ("A password request is already waiting", |s| {
                s.show_unlock_waiting("too many", || {})
            }),
            ("different versions", |s| {
                s.show_version_mismatch("no Access1", || {})
            }),
            ("Cannot reach the Nam-tor daemon", |s| {
                s.show_offline("no reply", || {})
            }),
        ];
        let mut shell = Shell::new(&application("gates"));
        let pages = |shell: &Shell| -> Vec<gtk4::Widget> {
            vec![
                shell.profiles_page().clone().upcast(),
                shell.auth_page().clone().upcast(),
                shell.system_page().clone().upcast(),
            ]
        };

        for (says, show) in under_way {
            show(&mut shell);
            for page in pages(&shell) {
                assert!(common::text_of(&page).contains(says), "{says}");
                let spinner = common::first_widget_of_type::<gtk4::Spinner>(&page)
                    .unwrap_or_else(|| panic!("{says}: a spinner"));
                assert!(spinner.is_spinning(), "{says}: the spinner turns");
                assert_eq!(
                    common::count_widgets_of_type::<gtk4::Button>(&page),
                    0,
                    "{says}: nothing to press while it is under way"
                );
                assert!(
                    common::has_accessible_role(&page, gtk4::AccessibleRole::Status),
                    "{says}: what is going on is announced"
                );
            }
        }
        for (says, show) in with_a_button {
            show(&mut shell);
            for page in pages(&shell) {
                assert!(common::text_of(&page).contains(says), "{says}");
                assert_eq!(
                    common::count_widgets_of_type::<gtk4::Spinner>(&page),
                    0,
                    "{says}: nothing is under way"
                );
                let mut buttons = Vec::new();
                common::for_each_button(&page, &mut |b| buttons.push(b.clone()));
                assert_eq!(buttons.len(), 1, "{says}: one thing to do");
                let button = &buttons[0];
                assert!(button.uses_underline(), "{says}: a mnemonic");
                assert!(
                    gtk4::test_accessible_has_property(button, gtk4::AccessibleProperty::Label),
                    "{says}: the button is named for a screen reader"
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Starting: the window first, the daemon behind it
// ---------------------------------------------------------------------------

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use namtor_ui::app::Connector;
use namtor_ui::ManagerClient;

const UID: u32 = 1000;

fn enrol(bus: &FakeBus, name: &str) -> String {
    let session = bus.client.start_enrollment(UID, name).expect("start");
    bus.client.commit_profile(&session).expect("commit")
}

/// The fake's connector, counting the attempts made through it and
/// remembering which thread the last one ran on.
struct Reaching {
    connector: Connector,
    attempts: Arc<AtomicUsize>,
    thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
}

fn reaching(bus: &FakeBus) -> Reaching {
    let connect = bus.connector();
    let attempts = Arc::new(AtomicUsize::new(0));
    let thread = Arc::new(std::sync::Mutex::new(None));
    let (counted, ran_on) = (Arc::clone(&attempts), Arc::clone(&thread));
    Reaching {
        connector: Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            *ran_on.lock().expect("thread slot") = Some(std::thread::current().id());
            connect()
        }),
        attempts,
        thread,
    }
}

/// A fake that asks for the unlock as the daemon asks anybody but root, and
/// whose password dialog stays up for `dialog`.
fn locked_bus(dialog: Duration) -> FakeBus {
    let bus = FakeBus::spawn().expect("spawn fake bus");
    enrol(&bus, "Alice");
    bus.require_unlock();
    bus.set_delay("Access1.Unlock", dialog);
    bus
}

/// Issue #45, and the complaint behind it: no window until the password
/// dialog had been answered. The window is there at once and says what is
/// going on; the main loop turns while the daemon is contacted and while the
/// dialog is up; then the app is on the page.
#[test]
fn the_window_is_there_before_the_unlock_is_answered_and_stays_alive() {
    /// How long the person takes over the password dialog.
    const DIALOG: Duration = Duration::from_millis(900);

    common::run_gtk_test(|| {
        let bus = locked_bus(DIALOG);
        let reach = reaching(&bus);
        let app = application("start");

        let started = Instant::now();
        let rc = AppController::build_with(&app, Arc::clone(&reach.connector));
        rc.borrow().present();
        let built_in = started.elapsed();
        let turns = common::LoopTurns::start();
        let window = rc.borrow().shell_for_test().window().clone();

        assert!(
            built_in < DIALOG / 3,
            "starting the app waited for the daemon: {built_in:?}"
        );
        assert!(window.is_visible(), "the window is presented at once");
        assert!(!bus.is_unlocked(), "and nobody has answered anything yet");
        assert!(
            profiles_text(&rc).contains("Connecting…"),
            "it says what is going on:\n{}",
            profiles_text(&rc)
        );
        assert!(
            common::button_labelled(&window_of(&rc), "_Retry").is_none()
                && common::button_labelled(&window_of(&rc), "_Unlock").is_none(),
            "with nothing to press while it is going on"
        );

        // Connected: the dialog is up, and the page says to look for it.
        assert!(
            common::pump_until(common::SETTLE, || {
                profiles_text(&rc).contains("Waiting for authentication…")
            }),
            "the page never said the dialog is up:\n{}",
            profiles_text(&rc)
        );
        assert!(
            common::pump_until(common::SETTLE, || bus.calls("Access1.Unlock") == 1),
            "the daemon was asked to unlock"
        );
        assert!(!bus.is_unlocked(), "and the dialog is not answered yet");
        assert!(window.is_visible());
        assert!(rc.try_borrow_mut().is_ok(), "the controller is not held");

        // Answered: the app.
        assert!(
            common::pump_until(common::SETTLE, || profiles_text(&rc).contains("Alice")),
            "the app never came up:\n{}",
            profiles_text(&rc)
        );
        let took = started.elapsed();
        assert!(took >= DIALOG, "the dialog took its time: {took:?}");
        assert!(bus.is_unlocked());
        assert!(!rc.borrow().is_offline_for_test());
        let text = profiles_text(&rc);
        assert!(
            !text.contains("Waiting for authentication") && !text.contains("Connecting"),
            "{text}"
        );

        // The loop turned all the while. A loop held up for the length of
        // the dialog has almost nothing to show for it.
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(DIALOG),
            "the main loop turned {} times in {took:?} while the daemon was waited for",
            turns.so_far()
        );
        // And it was not the GTK thread that waited.
        let connected_on = reach
            .thread
            .lock()
            .expect("thread slot")
            .expect("an attempt");
        assert_ne!(connected_on, std::thread::current().id());
        assert_eq!(reach.attempts.load(Ordering::SeqCst), 1);
    });
}

/// No second attempt starts while one is under way, whoever asks for it.
#[test]
fn a_retry_while_one_is_under_way_is_ignored() {
    const DIALOG: Duration = Duration::from_millis(600);

    common::run_gtk_test(|| {
        let bus = locked_bus(DIALOG);
        // The first unlock is refused, to get a page with a button on it.
        bus.set_delay("Access1.Unlock", Duration::ZERO);
        bus.set_unlock(Err(ManagerError::Denied("org.namtor.manage".into())));
        let reach = reaching(&bus);
        let rc = AppController::build_with(&application("once"), Arc::clone(&reach.connector));
        // Asked again before the first attempt has got anywhere.
        rc.borrow_mut().retry_connection(&rc);
        rc.borrow_mut().retry_connection(&rc);
        common::wait_for_text(&window_of(&rc), "Locked");
        assert_eq!(
            reach.attempts.load(Ordering::SeqCst),
            1,
            "one attempt to connect, whatever was pressed meanwhile"
        );
        assert_eq!(bus.calls("Access1.Unlock"), 1);

        // Unlock, with a dialog that stays up; and more presses meanwhile.
        bus.set_unlock(Ok(()));
        bus.set_delay("Access1.Unlock", DIALOG);
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "Waiting for authentication…");
        assert!(
            common::button_labelled(&window_of(&rc), "_Unlock").is_none(),
            "the button is not on the page while the dialog is up"
        );
        rc.borrow_mut().retry_connection(&rc);
        rc.borrow_mut().retry_connection(&rc);
        assert!(
            profiles_text(&rc).contains("Waiting for authentication…"),
            "a retry during the unlock must not throw the page away:\n{}",
            profiles_text(&rc)
        );

        common::wait_for_text(&window_of(&rc), "Alice");
        assert_eq!(
            bus.calls("Access1.Unlock"),
            2,
            "one dialog for one press: the refused one, and this one"
        );
        assert_eq!(
            reach.attempts.load(Ordering::SeqCst),
            1,
            "and the unlock was made on the connection there was"
        );
    });
}

/// Each answer the daemon has for an unlock, through the app's own path, and
/// what the page's button does from there.
#[test]
fn each_outcome_of_starting_reaches_its_page() {
    common::run_gtk_test(|| {
        // Refused, then unlocked on the same connection.
        let bus = locked_bus(Duration::ZERO);
        bus.set_unlock(Err(ManagerError::Denied("org.namtor.manage".into())));
        let reach = reaching(&bus);
        let rc = AppController::build_with(&application("denied"), Arc::clone(&reach.connector));
        common::wait_for_text(&window_of(&rc), "enter an administrator password");
        assert!(rc.borrow().is_offline_for_test());
        bus.set_unlock(Ok(()));
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "Alice");
        assert_eq!(reach.attempts.load(Ordering::SeqCst), 1);

        // Nobody to ask, then an agent turns up.
        let bus = locked_bus(Duration::ZERO);
        bus.set_unlock(Err(ManagerError::UnlockUnavailable(NO_AGENT.into())));
        let reach = reaching(&bus);
        let rc = AppController::build_with(&application("noagent"), Arc::clone(&reach.connector));
        common::wait_for_text(&window_of(&rc), "No password dialog could be shown");
        assert!(profiles_text(&rc).contains("No authentication agent is running"));
        bus.set_unlock(Ok(()));
        common::press(&window_of(&rc), "_Try Again");
        common::wait_for_text(&window_of(&rc), "Alice");
        assert_eq!(reach.attempts.load(Ordering::SeqCst), 1, "same connection");
        assert_eq!(bus.calls("Access1.Unlock"), 2);

        // A request is waiting already.
        let bus = locked_bus(Duration::ZERO);
        bus.set_unlock(Err(ManagerError::State(
            "too many unlock requests are waiting for their answer".into(),
        )));
        let rc = AppController::build_with(&application("waiting"), Arc::new(bus.connector()));
        common::wait_for_text(&window_of(&rc), "A password request is already waiting");
        assert!(profiles_text(&rc).contains("too many unlock requests"));

        // A daemon from before the unlock. Restarted, it is found by a new
        // attempt to connect.
        let bus = locked_bus(Duration::ZERO);
        bus.remove_access().expect("remove Access1");
        let reach = reaching(&bus);
        let rc = AppController::build_with(&application("old"), Arc::clone(&reach.connector));
        common::wait_for_text(&window_of(&rc), "different versions");
        assert!(profiles_text(&rc).contains("org.namtor.Access1"));
        common::press(&window_of(&rc), "_Retry");
        assert!(
            common::pump_until(common::SETTLE, || reach.attempts.load(Ordering::SeqCst)
                == 2),
            "Retry on the version page connects again"
        );
        common::wait_for_text(&window_of(&rc), "different versions");

        // No daemon at all, then one.
        let bus = locked_bus(Duration::ZERO);
        let found = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connect = bus.connector();
        let is_there = Arc::clone(&found);
        let connector: Connector = Arc::new(move || {
            if is_there.load(Ordering::SeqCst) {
                connect()
            } else {
                Err(ManagerError::DaemonUnavailable(
                    "the daemon did not answer in time".into(),
                ))
            }
        });
        let rc = AppController::build_with(&application("offline"), connector);
        common::wait_for_text(&window_of(&rc), "Cannot reach the Nam-tor daemon");
        assert!(
            profiles_text(&rc).contains("did not answer in time"),
            "what the connection's time limit says is on the page:\n{}",
            profiles_text(&rc)
        );
        found.store(true, Ordering::SeqCst);
        common::press(&window_of(&rc), "_Retry");
        common::wait_for_text(&window_of(&rc), "Alice");
        assert!(!rc.borrow().is_offline_for_test());
    });
}

/// Issue #45: a daemon that is alive and has stopped answering used to hang
/// the app for good, with no window. Now the connection gives up after its
/// limit (150 s for the app, longer than the 120 s the daemon gives a
/// password dialog; a fraction of a second here), and the window, which has
/// been there and alive all along, shows the offline page with what
/// happened and Retry.
#[test]
fn a_daemon_that_never_answers_while_it_is_reached_ends_on_the_offline_page() {
    /// The connection's limit in this test, and how long the fake sits on
    /// the call.
    const LIMIT: Duration = Duration::from_millis(600);
    const SILENCE: Duration = Duration::from_millis(2500);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn_with_method_timeout(LIMIT).expect("spawn fake bus");
        bus.require_unlock();
        bus.set_delay("Access1.Unlock", SILENCE);

        let started = Instant::now();
        let rc = AppController::build_with(&application("silent"), Arc::new(bus.connector()));
        rc.borrow().present();
        let turns = common::LoopTurns::start();
        assert!(
            rc.borrow().shell_for_test().window().is_visible(),
            "the window is there"
        );

        common::wait_for_text(&window_of(&rc), "Cannot reach the Nam-tor daemon");
        let gave_up_after = started.elapsed();
        assert!(
            gave_up_after >= LIMIT && gave_up_after < SILENCE,
            "the limit is what ended the wait: {gave_up_after:?}"
        );
        assert!(
            profiles_text(&rc).contains("did not answer in time"),
            "the page says what happened:\n{}",
            profiles_text(&rc)
        );
        assert!(common::button_labelled(&window_of(&rc), "_Retry").is_some());
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(LIMIT),
            "the main loop turned {} times in {gave_up_after:?}",
            turns.so_far()
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

// ---------------------------------------------------------------------------
// Locked out again: the daemon was restarted under a window that had unlocked
// ---------------------------------------------------------------------------

/// The app, started and unlocked against `bus` through its own path.
fn started_app(bus: &FakeBus, id: &str) -> (ControllerRc, Reaching) {
    let reach = reaching(bus);
    let rc = AppController::build_with(&application(id), Arc::clone(&reach.connector));
    common::wait_for_text(&window_of(&rc), "Alice");
    (rc, reach)
}

fn first_profile_switch(rc: &ControllerRc) -> gtk4::Switch {
    let page: gtk4::Widget = rc
        .borrow()
        .shell_for_test()
        .profiles_page()
        .clone()
        .upcast();
    common::first_widget_of_type::<gtk4::Switch>(&page).expect("a profile switch")
}

/// A daemon that was restarted has forgotten that this window unlocked it,
/// and answers the next change with a challenge. The window used to say
/// "close the settings and open them again". It offers to unlock where it
/// stands, on the connection it has, and the person repeats what they were
/// doing.
#[test]
fn a_window_the_daemon_forgot_unlocks_in_place_and_the_action_can_be_repeated() {
    common::run_gtk_test(|| {
        let bus = locked_bus(Duration::ZERO);
        let (rc, reach) = started_app(&bus, "relock");
        assert_eq!(bus.calls("Access1.Unlock"), 1);
        let enabled_before = bus.client.list_profiles().expect("list")[0].enabled;

        // The daemon restarts. The person flips a profile's switch.
        bus.require_unlock();
        first_profile_switch(&rc).set_active(!enabled_before);

        common::wait_for_text(&window_of(&rc), "This window is locked again");
        let text = profiles_text(&rc);
        assert!(text.contains("restarted"), "it says why:\n{text}");
        assert!(text.contains("Nothing was changed"), "{text}");
        assert!(
            !text.contains("Close the settings") && !text.contains("open them again"),
            "nobody has to restart the app for this:\n{text}"
        );
        assert_eq!(
            bus.client.list_profiles().expect("list")[0].enabled,
            enabled_before,
            "and nothing was changed"
        );

        // Nothing asks for the password by itself: a dialog that comes up
        // unasked is one nobody should answer.
        common::pump_for(Duration::from_millis(1200));
        assert_eq!(
            bus.calls("Access1.Unlock"),
            1,
            "the password dialog was raised without anybody asking for it"
        );
        assert!(profiles_text(&rc).contains("This window is locked again"));

        // Unlock: on the same connection, and the app is back.
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "Alice");
        assert_eq!(bus.calls("Access1.Unlock"), 2);
        assert_eq!(
            reach.attempts.load(Ordering::SeqCst),
            1,
            "no new connection: the daemon knows a caller by its connection"
        );
        assert!(!profiles_text(&rc).contains("locked again"));
        assert!(
            !profiles_text(&rc).contains("Authentication required"),
            "the challenge is not left on the page:\n{}",
            profiles_text(&rc)
        );

        // The same action again, and now it is done.
        first_profile_switch(&rc).set_active(!enabled_before);
        assert!(
            common::pump_until(common::SETTLE, || {
                bus.client.list_profiles().expect("list")[0].enabled != enabled_before
            }),
            "repeated after the unlock, the change goes through"
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// A refusal of the second unlock leaves the window locked, with its button.
#[test]
fn a_refused_unlock_in_place_stays_locked_with_its_button() {
    common::run_gtk_test(|| {
        let bus = locked_bus(Duration::ZERO);
        let (rc, _reach) = started_app(&bus, "relock.refused");
        let enabled_before = bus.client.list_profiles().expect("list")[0].enabled;
        bus.require_unlock();
        first_profile_switch(&rc).set_active(!enabled_before);
        common::wait_for_text(&window_of(&rc), "This window is locked again");

        bus.set_unlock(Err(ManagerError::Denied("org.namtor.manage".into())));
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "enter an administrator password");

        bus.set_unlock(Ok(()));
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "Alice");
    });
}

/// The recognition test is challenged like any other action, and leads to
/// the same page.
#[test]
fn a_challenged_recognition_test_leads_to_the_locked_page() {
    common::run_gtk_test(|| {
        let bus = locked_bus(Duration::ZERO);
        let (rc, _reach) = started_app(&bus, "relock.test");
        bus.require_unlock();

        common::press(&window_of(&rc), "_Test");

        common::wait_for_text(&window_of(&rc), "This window is locked again");
        common::press(&window_of(&rc), "_Unlock");
        common::wait_for_text(&window_of(&rc), "Alice");
        let text = profiles_text(&rc);
        assert!(
            !text.contains("The test was not run"),
            "what the test said while locked out is not left on the page:\n{text}"
        );
        common::press(&window_of(&rc), "_Test");
        common::wait_for_text(&window_of(&rc), "Recognised");
    });
}
