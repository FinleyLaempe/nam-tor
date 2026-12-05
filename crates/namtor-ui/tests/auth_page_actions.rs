// SPDX-License-Identifier: GPL-3.0-only
//! The switches on the Authentication page, in the app: each one changes the
//! PAM configuration through the daemon, which edits files and may take its
//! time over it.
//!
//! The component's own logic — one call per press, the confirmation for a
//! high-impact service, the switch following what the daemon reports — is
//! tested in `ui_bug_fixes.rs` against the in-memory fake. Here it is the
//! app's side: the call is made off the GTK thread (issue #45), and a window
//! the daemon has forgotten is offered the unlock instead of an error.

mod common;

use std::time::{Duration, Instant};

use gtk4::prelude::*;
use libadwaita::prelude::*;
use namtor_client::fake_bus::FakeBus;
use namtor_client::types::ManagerError;
use namtor_ui::app::{AppController, ControllerRc};
use namtor_ui::ManagerClient;

/// The fake's service that applies at once, and its high-impact one.
const SAFE: &str = "polkit-1";
const HIGH_IMPACT: &str = "gdm-password";

fn open_app(bus: &FakeBus, id: &str) -> ControllerRc {
    let app = libadwaita::Application::builder()
        .application_id(format!("org.namtor.test.auth.{id}"))
        .build();
    // Kept for the life of the test thread: the window belongs to it.
    std::mem::forget(app.hold());
    AppController::new_online_for_test(&app, bus.observer())
}

fn auth_page(rc: &ControllerRc) -> gtk4::Widget {
    rc.borrow().shell_for_test().auth_page().clone().upcast()
}

/// The switch of one service. It carries the service id in its tooltip.
fn switch_of(rc: &ControllerRc, service: &str) -> gtk4::Switch {
    fn find(widget: &gtk4::Widget, needle: &str) -> Option<gtk4::Switch> {
        if let Some(switch) = widget.downcast_ref::<gtk4::Switch>() {
            if switch.tooltip_text().is_some_and(|t| t.contains(needle)) {
                return Some(switch.clone());
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = find(&c, needle) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }
    find(&auth_page(rc), &format!("({service})"))
        .unwrap_or_else(|| panic!("no switch for {service}"))
}

fn enabled(bus: &FakeBus, service: &str) -> bool {
    bus.client
        .list_pam_services()
        .expect("list services")
        .into_iter()
        .find(|s| s.id == service)
        .unwrap_or_else(|| panic!("the fake has no service {service}"))
        .enabled
}

/// A dialog that is open on this app's window and whose heading contains
/// `needle`. On this window only: the tests of this file share one GTK
/// thread, and a dialog an earlier one closed can still be on its way out.
fn open_dialog(rc: &ControllerRc, needle: &str) -> Option<libadwaita::MessageDialog> {
    let window: gtk4::Window = rc.borrow().shell_for_test().window().clone().upcast();
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<libadwaita::MessageDialog>().ok())
        .find(|d| {
            d.is_visible()
                && d.transient_for().as_ref() == Some(&window)
                && d.heading().is_some_and(|h| h.contains(needle))
        })
}

/// The daemon takes its time over a PAM change. The press returns at once,
/// the window stays alive, and when the daemon has answered the switch shows
/// what it did.
#[test]
fn a_slow_service_change_does_not_freeze_the_window() {
    const SLOW: Duration = Duration::from_millis(900);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = open_app(&bus, "slow");
        bus.set_delay("Manager2.SetPamServiceEnabled", SLOW);
        let switch = switch_of(&rc, SAFE);
        assert!(!switch.is_active());

        let turns = common::LoopTurns::start();
        let pressed = Instant::now();
        switch.set_active(true);
        let handler_took = pressed.elapsed();

        assert!(
            handler_took < SLOW / 4,
            "the switch's handler waited for the daemon: {handler_took:?}"
        );
        assert!(rc.try_borrow_mut().is_ok(), "the controller is not held");
        // Waited for without asking the fake anything over the bus: it has
        // one thread, and a question from here would wait behind the change
        // and hold this loop up by itself.
        assert!(
            common::pump_until(common::SETTLE, || {
                bus.calls("Manager2.SetPamServiceEnabled") == 1
            }),
            "the daemon was never asked"
        );
        assert!(
            common::pump_until(common::SETTLE, || {
                pressed.elapsed() >= SLOW
                    && switch_of(&rc, SAFE).is_active()
                    && !rc.borrow().shell_for_test().is_busy()
            }),
            "the change never came back"
        );
        let took = pressed.elapsed();
        assert!(took >= SLOW, "the fake took its time: {took:?}");
        assert!(enabled(&bus, SAFE), "the daemon made the change");
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(SLOW),
            "the main loop turned {} times in {took:?} while the daemon was waited for",
            turns.so_far()
        );
        common::pump_for(Duration::from_millis(100));
        assert!(switch_of(&rc, SAFE).is_active(), "the switch shows it");
        assert_eq!(
            bus.calls("Manager2.SetPamServiceEnabled"),
            1,
            "one press, one call"
        );
        assert!(
            open_dialog(&rc, "").is_none(),
            "and nothing to confirm or report"
        );
        assert!(!rc.borrow().shell_for_test().is_busy());
    });
}

/// A change the daemon refuses: the switch goes back to what is configured,
/// and a dialog says why.
#[test]
fn a_refused_service_change_puts_the_switch_back_and_says_why() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = open_app(&bus, "refused");
        bus.set_failure(
            "Manager2.SetPamServiceEnabled",
            Some(ManagerError::Rollback(
                "the PAM file could not be written".into(),
            )),
        );
        let switch = switch_of(&rc, SAFE);

        switch.set_active(true);

        assert!(
            common::pump_until(common::SETTLE, || open_dialog(&rc, "Rollback").is_some()),
            "the refusal is reported"
        );
        let dialog = open_dialog(&rc, "Rollback").expect("the dialog");
        assert!(
            dialog.body().contains("the PAM file could not be written"),
            "with the daemon's reason: {:?}",
            dialog.body()
        );
        assert!(
            !switch.is_active(),
            "the switch is back on what is configured"
        );
        assert!(!enabled(&bus, SAFE));
        assert_eq!(bus.calls("Manager2.SetPamServiceEnabled"), 1);
        dialog.close();
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// A high-impact service asks first, and asks the daemon nothing until the
/// answer is in. Confirmed, it is applied; not confirmed, the switch goes
/// back.
#[test]
fn a_high_impact_service_is_applied_only_after_it_is_confirmed() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = open_app(&bus, "highimpact");

        // Not confirmed.
        let switch = switch_of(&rc, HIGH_IMPACT);
        switch.set_active(true);
        assert!(
            common::pump_until(common::SETTLE, || open_dialog(&rc, "high-impact").is_some()),
            "the confirmation never came up"
        );
        assert_eq!(bus.calls("Manager2.SetPamServiceEnabled"), 0);
        let dialog = open_dialog(&rc, "high-impact").expect("the dialog");
        dialog.response("cancel");
        assert!(common::pump_until(common::SETTLE, || !dialog.is_visible()));
        assert!(
            !switch.is_active(),
            "not confirmed: the switch is off again"
        );
        common::pump_for(Duration::from_millis(100));
        assert_eq!(bus.calls("Manager2.SetPamServiceEnabled"), 0);
        assert!(!enabled(&bus, HIGH_IMPACT));

        // Confirmed.
        switch.set_active(true);
        assert!(
            common::pump_until(common::SETTLE, || open_dialog(&rc, "high-impact").is_some()),
            "the confirmation never came up the second time"
        );
        let dialog = open_dialog(&rc, "high-impact").expect("the dialog");
        dialog.response("confirm");
        assert!(
            common::pump_until(common::SETTLE, || enabled(&bus, HIGH_IMPACT)),
            "confirmed, the change reaches the daemon"
        );
        common::pump_for(Duration::from_millis(100));
        assert!(switch_of(&rc, HIGH_IMPACT).is_active());
        assert_eq!(bus.calls("Manager2.SetPamServiceEnabled"), 1);
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// A press while the daemon is still busy with the last one does nothing,
/// and the switch that was pressed does not claim otherwise.
#[test]
fn a_press_while_another_change_is_out_is_undone_on_the_switch() {
    const SLOW: Duration = Duration::from_millis(700);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = open_app(&bus, "busy");
        bus.set_delay("Manager2.SetPamServiceEnabled", SLOW);

        switch_of(&rc, SAFE).set_active(true);
        // Before the first has come back.
        let other = switch_of(&rc, HIGH_IMPACT);
        other.set_active(true);

        assert!(!other.is_active(), "the second press is not shown as done");
        assert!(
            common::pump_until(common::SETTLE, || enabled(&bus, SAFE)),
            "the first change goes through"
        );
        common::pump_for(Duration::from_millis(200));
        assert!(
            open_dialog(&rc, "high-impact").is_none(),
            "nothing was asked for it"
        );
        assert!(!enabled(&bus, HIGH_IMPACT));
        assert_eq!(bus.calls("Manager2.SetPamServiceEnabled"), 1);
    });
}

/// A window the daemon has forgotten (it was restarted) is offered the
/// unlock, not an error dialog that says to reopen the app.
#[test]
fn a_service_change_while_locked_out_leads_to_the_locked_page() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let rc = open_app(&bus, "lockedout");
        bus.require_unlock();

        switch_of(&rc, SAFE).set_active(true);

        common::wait_for_text(&auth_page(&rc), "This window is locked again");
        assert!(
            open_dialog(&rc, "").is_none(),
            "the locked page says it; a dialog on top would say it twice"
        );
        assert!(!enabled(&bus, SAFE));

        common::press(&auth_page(&rc), "_Unlock");
        assert!(
            common::pump_until(common::SETTLE, || {
                common::text_of(&auth_page(&rc)).contains("Authentication uses")
            }),
            "after the unlock the page is back:\n{}",
            common::text_of(&auth_page(&rc))
        );
        switch_of(&rc, SAFE).set_active(true);
        assert!(
            common::pump_until(common::SETTLE, || enabled(&bus, SAFE)),
            "repeated after the unlock, the change goes through"
        );
    });
}
