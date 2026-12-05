// SPDX-License-Identifier: GPL-3.0-only
//! The confirmation before a profile is deleted, from the button on the row
//! to what the Profiles page shows afterwards.
//!
//! The button was tested and the dialog's answers were not: nothing pressed
//! Delete, nothing pressed Cancel, and nothing looked at the page after a
//! deletion the daemon refused.

mod common;

use gtk4::prelude::*;
use libadwaita::prelude::*;
use namtor_client::fake_bus::FakeBus;
use namtor_client::types::ManagerError;
use namtor_ui::app::{AppController, ControllerRc};
use namtor_ui::ManagerClient;

const UID: u32 = 1000;

fn enrol(bus: &FakeBus, name: &str) -> String {
    let session = bus.client.start_enrollment(UID, name).expect("start");
    bus.client.commit_profile(&session).expect("commit")
}

fn open_app(bus: &FakeBus, id: &str) -> (ControllerRc, gtk4::Widget) {
    let app = libadwaita::Application::builder()
        .application_id(format!("org.namtor.test.dialogs.{id}"))
        .build();
    // Kept for the life of the test thread: the window belongs to it.
    std::mem::forget(app.hold());
    let rc = AppController::new_online_for_test(&app, bus.observer());
    let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();
    (rc, root)
}

/// The delete buttons on the Profiles page, in row order.
fn delete_buttons(root: &gtk4::Widget) -> Vec<gtk4::Button> {
    let mut found = Vec::new();
    common::for_each_button(root, &mut |b| {
        if b.icon_name().as_deref() == Some("user-trash-symbolic") {
            found.push(b.clone());
        }
    });
    found
}

/// The open confirmation on the window `root` is, among the toplevels. On
/// that window only: the tests of this file share one GTK thread, and a
/// dialog an earlier one answered can still be on its way out.
fn delete_dialog(root: &gtk4::Widget) -> Option<libadwaita::MessageDialog> {
    let window = root.downcast_ref::<gtk4::Window>().cloned();
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<libadwaita::MessageDialog>().ok())
        .find(|d| {
            d.is_visible()
                && d.transient_for() == window
                && d.heading().is_some_and(|h| h.contains("Delete profile"))
        })
}

/// Press the delete button of the row at `index` and hand back the dialog it
/// opens.
fn ask_to_delete(root: &gtk4::Widget, index: usize) -> libadwaita::MessageDialog {
    let buttons = delete_buttons(root);
    buttons
        .get(index)
        .unwrap_or_else(|| panic!("no delete button {index} among {}", buttons.len()))
        .emit_clicked();
    delete_dialog(root).expect("pressing delete asks first")
}

fn names_listed(bus: &FakeBus) -> Vec<String> {
    let mut names: Vec<String> = bus
        .client
        .list_profiles()
        .expect("list")
        .into_iter()
        .map(|p| p.name)
        .collect();
    names.sort();
    names
}

/// Wait until the dialog has gone and whatever its answer started is over.
fn settle(dialog: &libadwaita::MessageDialog, rc: &ControllerRc) {
    assert!(
        common::pump_until(common::SETTLE, || !dialog.is_visible()),
        "the dialog stayed open"
    );
    common::pump_for(std::time::Duration::from_millis(150));
    assert!(
        rc.try_borrow_mut().is_ok(),
        "the controller is not left borrowed"
    );
}

/// The dialog says which profile, opens on the answer that deletes nothing,
/// and marks the other one as the destructive one.
#[test]
fn the_dialog_names_the_profile_and_defaults_to_keeping_it() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Everyday");
        let (rc, root) = open_app(&bus, "asks");

        let dialog = ask_to_delete(&root, 0);

        assert!(
            dialog.heading().is_some_and(|h| h.contains("Everyday")),
            "{:?}",
            dialog.heading()
        );
        assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
        assert_eq!(dialog.close_response().as_str(), "cancel");
        assert_eq!(
            dialog.response_appearance("delete"),
            libadwaita::ResponseAppearance::Destructive
        );
        assert!(
            dialog.is_modal(),
            "the page behind it cannot be used meanwhile"
        );
        assert_eq!(
            bus.calls("Manager.DeleteProfile"),
            0,
            "asking deletes nothing"
        );

        dialog.response("cancel");
        settle(&dialog, &rc);
    });
}

/// Delete: that profile is gone from the daemon and from the page, the other
/// one is still there, and the dialog has closed.
#[test]
fn answering_delete_removes_that_profile_and_renders_the_list_again() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Everyday");
        enrol(&bus, "Glasses");
        let (rc, root) = open_app(&bus, "delete");
        assert_eq!(delete_buttons(&root).len(), 2);
        let text = common::text_of(&root);
        let first_is_everyday = text.find("Everyday") < text.find("Glasses");
        let (doomed, kept) = if first_is_everyday {
            ("Everyday", "Glasses")
        } else {
            ("Glasses", "Everyday")
        };

        let dialog = ask_to_delete(&root, 0);
        assert!(dialog.heading().is_some_and(|h| h.contains(doomed)));
        dialog.response("delete");
        settle(&dialog, &rc);

        assert_eq!(names_listed(&bus), [kept], "the daemon deleted that one");
        assert_eq!(bus.calls("Manager.DeleteProfile"), 1, "once");
        assert!(
            common::pump_until(common::SETTLE, || delete_buttons(&root).len() == 1),
            "the list was not rendered again: {} rows",
            delete_buttons(&root).len()
        );
        let text = common::text_of(&root);
        assert!(
            !text.contains(doomed),
            "the deleted profile is still shown:\n{text}"
        );
        assert!(
            text.contains(kept),
            "the other profile is gone too:\n{text}"
        );
        assert!(
            common::button_labelled(&root, "_Test").is_some(),
            "there is still a profile to test recognition against"
        );
    });
}

/// Deleting the last profile leaves the empty list and takes the recognition
/// test away with it: there is nothing left to test against.
#[test]
fn deleting_the_last_profile_leaves_the_empty_page() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Everyday");
        let (rc, root) = open_app(&bus, "last");
        assert!(common::button_labelled(&root, "_Test").is_some());

        let dialog = ask_to_delete(&root, 0);
        dialog.response("delete");
        settle(&dialog, &rc);

        assert!(names_listed(&bus).is_empty());
        common::wait_for_text(&root, "No profiles enrolled yet.");
        assert!(delete_buttons(&root).is_empty());
        assert!(common::button_labelled(&root, "_Test").is_none());
    });
}

/// Cancel, and closing the dialog without an answer: nothing is asked of the
/// daemon and the page is as it was.
#[test]
fn answering_cancel_or_closing_the_dialog_changes_nothing() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Everyday");
        enrol(&bus, "Glasses");
        let (rc, root) = open_app(&bus, "cancel");
        let before = common::text_of(&root);

        let dialog = ask_to_delete(&root, 0);
        dialog.response("cancel");
        settle(&dialog, &rc);

        // Escape and the window's close button answer with the close
        // response.
        let dialog = ask_to_delete(&root, 1);
        dialog.close();
        settle(&dialog, &rc);

        assert_eq!(bus.calls("Manager.DeleteProfile"), 0);
        assert_eq!(names_listed(&bus), ["Everyday", "Glasses"]);
        assert_eq!(delete_buttons(&root).len(), 2);
        assert_eq!(common::text_of(&root), before, "the page is unchanged");
    });
}

/// A deletion the daemon refuses is said on the page, with the daemon's
/// reason, and the profile is still listed: it is still there.
#[test]
fn a_deletion_that_fails_is_shown_and_the_profile_stays_listed() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        enrol(&bus, "Everyday");
        let (rc, root) = open_app(&bus, "fails");
        bus.set_failure(
            "Manager.DeleteProfile",
            Some(ManagerError::State("the store is read-only".into())),
        );

        let dialog = ask_to_delete(&root, 0);
        dialog.response("delete");
        settle(&dialog, &rc);

        common::wait_for_text(&root, "the store is read-only");
        let text = common::text_of(&root);
        assert!(
            text.contains("Operation failed"),
            "the condition is named:\n{text}"
        );
        assert!(
            text.contains("Everyday"),
            "the profile is still listed:\n{text}"
        );
        assert_eq!(delete_buttons(&root).len(), 1);
        assert_eq!(names_listed(&bus), ["Everyday"]);
        assert!(
            common::has_accessible_role(&root, gtk4::AccessibleRole::Alert),
            "the failure is announced to a screen reader"
        );

        // And it can be tried again once the cause is gone; the old failure
        // does not stay on the page.
        bus.set_failure("Manager.DeleteProfile", None);
        let dialog = ask_to_delete(&root, 0);
        dialog.response("delete");
        settle(&dialog, &rc);
        common::wait_for_text(&root, "No profiles enrolled yet.");
        assert!(
            !common::text_of(&root).contains("the store is read-only"),
            "a failure that is over is still shown:\n{}",
            common::text_of(&root)
        );
    });
}

/// Issue #45: a daemon that takes the call and never answers it. The
/// connection gives up after its limit (150 s for the app; a fraction of a
/// second here), and what the page then shows is a daemon that is not
/// answering, with the steps that go with that, and a window that can be
/// used again. Meanwhile the window is alive and its controls are off.
#[test]
fn a_deletion_the_daemon_never_answers_ends_in_an_error_and_gives_the_window_back() {
    use std::time::{Duration, Instant};

    /// The connection's limit in this test, and how long the fake sits on
    /// the call.
    const LIMIT: Duration = Duration::from_millis(600);
    const SILENCE: Duration = Duration::from_millis(2500);

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn_with_method_timeout(LIMIT).expect("spawn fake bus");
        enrol(&bus, "Everyday");
        let (rc, root) = open_app(&bus, "silent");
        bus.set_delay("Manager.DeleteProfile", SILENCE);

        let turns = common::LoopTurns::start();
        let dialog = ask_to_delete(&root, 0);
        let answered = Instant::now();
        dialog.response("delete");
        assert!(
            answered.elapsed() < LIMIT / 3,
            "the dialog's answer waited for the daemon: {:?}",
            answered.elapsed()
        );

        // While the daemon is waited for, the controls go off.
        assert!(
            common::pump_until(common::SETTLE, || rc.borrow().shell_for_test().is_busy()),
            "the controls stayed on while the daemon was waited for"
        );

        common::wait_for_text(&root, "did not answer in time");
        let gave_up_after = answered.elapsed();
        assert!(
            gave_up_after >= LIMIT && gave_up_after < SILENCE,
            "the limit is what ended the wait: {gave_up_after:?}"
        );
        let text = common::text_of(&root);
        assert!(
            text.contains("Daemon unavailable"),
            "the condition:\n{text}"
        );
        assert!(
            text.contains("journalctl -u namtor-daemon"),
            "and where to look:\n{text}"
        );
        assert!(
            text.contains("Everyday"),
            "the profile is still listed:\n{text}"
        );
        assert!(
            !rc.borrow().shell_for_test().is_busy(),
            "the controls are back"
        );
        assert!(
            turns.so_far() >= common::LoopTurns::at_least(LIMIT),
            "the main loop turned {} times in {gave_up_after:?}",
            turns.so_far()
        );
        assert!(rc.try_borrow_mut().is_ok());
    });
}

/// A profile that is already gone when its deletion is confirmed — removed
/// from a terminal while the page was open — cannot be deleted, and must not
/// stay on the page as if it could be.
#[test]
fn a_profile_that_was_already_gone_does_not_stay_on_the_page() {
    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let id = enrol(&bus, "Everyday");
        enrol(&bus, "Glasses");
        let (rc, root) = open_app(&bus, "gone");
        let text = common::text_of(&root);
        let index = usize::from(text.find("Everyday") > text.find("Glasses"));

        // Somebody else deletes it; the daemon then has nothing to delete.
        bus.client
            .delete_profile(UID, &namtor_ui::ProfileId(id.clone()))
            .expect("delete behind the app's back");
        bus.set_failure("Manager.DeleteProfile", Some(ManagerError::NotFound(id)));

        let dialog = ask_to_delete(&root, index);
        assert!(dialog.heading().is_some_and(|h| h.contains("Everyday")));
        dialog.response("delete");
        settle(&dialog, &rc);

        assert!(
            common::pump_until(common::SETTLE, || delete_buttons(&root).len() == 1),
            "a profile that no longer exists is still listed:\n{}",
            common::text_of(&root)
        );
        let text = common::text_of(&root);
        assert!(text.contains("Glasses"), "{text}");
        assert!(
            text.contains("Not found"),
            "and the page says why nothing was deleted:\n{text}"
        );
    });
}
