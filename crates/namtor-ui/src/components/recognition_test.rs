// SPDX-License-Identifier: GPL-3.0-only
//! "Test recognition" on the Profiles page (issue #51).
//!
//! Somebody who has enrolled their face wants to know whether it works
//! before they rely on it, and how well. The group built here has one
//! action: the daemon looks at the camera once, compares what it sees with
//! the user's profiles, and the page says what came of it.
//!
//! This is the one place in the app that shows a similarity, and it is here
//! on terms the daemon enforces and this module keeps to:
//!
//! - the daemon answers a connection that has unlocked the manager, about
//!   its own user, and says no more than a verdict, two whole percentages
//!   and whether the liveness check passed;
//! - the test is no login: it unlocks nothing and counts for nothing;
//! - here the report goes from the reply into the two lines of the result
//!   row and nowhere else: not into the view model, not to disk, not into a
//!   log line;
//! - the number is called a similarity, because that is what it is. It says
//!   how close two faces are, not how sure anybody is, and no string in this
//!   file may suggest otherwise (`tests/recognition_test.rs` holds the
//!   wording to that).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::{ActionRowExt, PreferencesGroupExt, PreferencesRowExt};

use crate::client::{
    LivenessCheck, ManagerError, ManagerResult, RecognitionReport, RecognitionVerdict,
};
use crate::{tr, tr_args};

/// The slot the Test button reads its action from.
type TestCallback = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// The libadwaita style classes a result can be tinted with.
const TONE_CLASSES: [&str; 3] = ["success", "warning", "error"];

/// How a finished test is dressed: which icon, which colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// The face was recognised.
    Recognised,
    /// A face was seen and not recognised.
    NotRecognised,
    /// There was nothing to judge: no face, no profile, a camera in use.
    Inconclusive,
    /// The test could not be run.
    Failed,
}

/// What the page says about a finished test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// The outcome in a word or three.
    pub headline: String,
    /// The line under it: the numbers, or what to do next.
    pub detail: String,
    pub tone: Tone,
}

/// The two lines for the outcome of a test.
///
/// The numbers appear only where the daemon reported a comparison: for a
/// match, and for a face that passed the liveness check and was not similar
/// enough. Everywhere else the similarity on the wire is a zero that stands
/// for "none", and printing it would claim a comparison nobody made.
pub fn summarize(result: &ManagerResult<RecognitionReport>) -> Summary {
    let said = |headline: String, detail: String, tone: Tone| Summary {
        headline,
        detail,
        tone,
    };
    let report = match result {
        Ok(report) => report,
        Err(err) => return summarize_failure(err),
    };
    match (report.verdict, report.liveness) {
        (RecognitionVerdict::Match, _) => {
            said(tr("Recognised"), compared(report), Tone::Recognised)
        }
        (RecognitionVerdict::NoMatch, LivenessCheck::Passed) => {
            said(tr("Not recognised"), compared(report), Tone::NotRecognised)
        }
        (RecognitionVerdict::NoMatch, LivenessCheck::Failed) => said(
            tr("Not recognised"),
            tr("The liveness check failed, so the face was not compared."),
            Tone::NotRecognised,
        ),
        (RecognitionVerdict::NoMatch, LivenessCheck::NotChecked) => said(
            tr("Not recognised"),
            tr("The face could not be compared. Try again."),
            Tone::NotRecognised,
        ),
        (RecognitionVerdict::NoFace, _) => said(
            tr("No face found"),
            tr("Look straight at the camera from an arm's length and try again."),
            Tone::Inconclusive,
        ),
        (RecognitionVerdict::NoProfile, _) => said(
            tr("No profile to compare with"),
            tr("Enroll a face first."),
            Tone::Inconclusive,
        ),
    }
}

/// The numbers line: "Similarity 71 % (accepted from 36 %) · Liveness check
/// passed".
fn compared(report: &RecognitionReport) -> String {
    let numbers = tr_args(
        "Similarity {} % (accepted from {} %)",
        &[
            &report.similarity_percent.to_string(),
            &report.accept_from_percent.to_string(),
        ],
    );
    match report.liveness {
        LivenessCheck::Passed => format!("{numbers} · {}", tr("Liveness check passed")),
        LivenessCheck::Failed | LivenessCheck::NotChecked => numbers,
    }
}

/// A test that did not get as far as a verdict.
fn summarize_failure(err: &ManagerError) -> Summary {
    let (headline, detail, tone) = match err {
        // The phrase the lock screen uses for the same condition (spec §8.3).
        ManagerError::CameraBusy(_) => (
            tr("Camera is busy"),
            tr(
                "An enrollment, a login or another program is using the camera. \
                Try again in a moment.",
            ),
            Tone::Inconclusive,
        ),
        // Unlocked once, and not any more: the daemon was restarted
        // underneath this window and has forgotten it. The app puts the
        // locked page up, whose button unlocks again.
        ManagerError::Challenge(_) => (
            tr("The test was not run"),
            tr(
                "The Nam-tor daemon was restarted and no longer knows this window. \
                Unlock again and repeat the test.",
            ),
            Tone::Failed,
        ),
        ManagerError::Denied(_) => (
            tr("The test was not run"),
            tr("The Nam-tor daemon refused it for this user."),
            Tone::Failed,
        ),
        ManagerError::IncompatibleVersion(_) => (
            tr("The test was not run"),
            tr("The running Nam-tor daemon is older than these settings. \
                Restart it and try again."),
            Tone::Failed,
        ),
        ManagerError::DaemonUnavailable(_) | ManagerError::ServiceNotRegistered => (
            tr("The test was not run"),
            tr("The Nam-tor daemon did not answer."),
            Tone::Failed,
        ),
        // The daemon's own account of what stopped it, which is fixed text
        // on its side and is shown as it came.
        ManagerError::State(said) => (
            tr("The test could not be completed"),
            tr_args("The Nam-tor daemon said: {}", &[said]),
            Tone::Failed,
        ),
        other => (
            tr("The test could not be completed"),
            other.to_string(),
            Tone::Failed,
        ),
    };
    Summary {
        headline,
        detail,
        tone,
    }
}

/// The two lines for a test the app stopped waiting for.
///
/// Not an answer from the daemon: there was none in the time a test takes.
/// The likeliest reason is said, because it is the one the person can do
/// something about.
pub fn unfinished() -> Summary {
    Summary {
        headline: tr("The test did not finish"),
        detail: tr(
            "The Nam-tor daemon did not answer in the time a test takes. The camera may \
             have stopped delivering pictures. Try again; if it happens again, restart \
             the daemon.",
        ),
        tone: Tone::Failed,
    }
}

/// The group on the Profiles page: a row with the Test button, and under it
/// a row that says a test is running and then what it found.
///
/// Built once and kept for the life of the window. The Profiles page is
/// rebuilt whenever a profile changes; a result rebuilt with it would vanish
/// the moment a switch was flipped.
pub struct RecognitionTestView {
    group: adw::PreferencesGroup,
    button: gtk4::Button,
    spinner: gtk4::Spinner,
    result_row: adw::ActionRow,
    result_icon: gtk4::Image,
    /// What pressing the button does. Replaced on every render of the page,
    /// while the button and its one signal handler stay.
    on_test: TestCallback,
    running: Cell<bool>,
    has_result: Cell<bool>,
}

impl RecognitionTestView {
    pub fn new() -> Self {
        let group = adw::PreferencesGroup::builder()
            .title(tr("Test recognition"))
            .description(tr(
                "Check that your face is recognised before you rely on it. \
                 The test unlocks nothing and is not counted as a login attempt.",
            ))
            .build();
        group.update_property(&[gtk4::accessible::Property::Label(&tr(
            "Test recognition group",
        ))]);

        let hint = tr("Scan your face once and compare it with your profiles");
        let button = gtk4::Button::builder()
            .label(tr("_Test"))
            .use_underline(true)
            .valign(gtk4::Align::Center)
            .tooltip_text(&hint)
            .build();
        button.update_property(&[
            gtk4::accessible::Property::Label(&tr("Test recognition")),
            gtk4::accessible::Property::Description(&hint),
        ]);

        let spinner = gtk4::Spinner::builder()
            .valign(gtk4::Align::Center)
            .visible(false)
            .build();

        let action_row = adw::ActionRow::builder()
            .title(tr("Scan your face once"))
            .subtitle(tr("Look at the camera as you do to log in."))
            .subtitle_lines(0)
            .build();
        action_row.add_suffix(&spinner);
        action_row.add_suffix(&button);
        action_row.set_activatable_widget(Some(&button));
        group.add(&action_row);

        let result_icon = gtk4::Image::from_icon_name("dialog-information-symbolic");
        let result_row = adw::ActionRow::builder()
            .subtitle_lines(0)
            .visible(false)
            .build();
        result_row.add_prefix(&result_icon);
        // A status region: what the row says is announced when it changes,
        // which is once when a test starts and once when it ends.
        result_row.set_accessible_role(gtk4::AccessibleRole::Status);
        group.add(&result_row);

        let on_test: TestCallback = Rc::new(RefCell::new(None));
        let pressed = Rc::clone(&on_test);
        button.connect_clicked(move |_| {
            // Cloned out first: the callback may re-render the page, which
            // replaces the callback while it is running.
            let callback = pressed.borrow().clone();
            if let Some(callback) = callback {
                callback();
            }
        });

        Self {
            group,
            button,
            spinner,
            result_row,
            result_icon,
            on_test,
            running: Cell::new(false),
            has_result: Cell::new(false),
        }
    }

    pub fn group(&self) -> &adw::PreferencesGroup {
        &self.group
    }

    /// What pressing Test does, from now on.
    pub fn set_on_test(&self, on_test: impl Fn() + 'static) {
        *self.on_test.borrow_mut() = Some(Rc::new(on_test));
    }

    /// Whether a test has been started and has not reported back.
    pub fn is_running(&self) -> bool {
        self.running.get()
    }

    /// Whether the outcome of a test is on the page.
    pub fn has_result(&self) -> bool {
        self.has_result.get()
    }

    /// A test has been started: say so, and take the button away until it
    /// is over.
    pub fn show_running(&self) {
        self.running.set(true);
        self.has_result.set(false);
        self.button.set_sensitive(false);
        self.spinner.set_visible(true);
        self.spinner.set_spinning(true);
        self.result_icon.set_visible(false);
        self.say(
            &tr("Looking for your face…"),
            &tr("Keep looking at the camera. This takes a few seconds."),
            None,
        );
    }

    /// The test is over: put what it found in place of the running state.
    pub fn show_result(&self, result: &ManagerResult<RecognitionReport>) {
        self.show_summary(&summarize(result));
    }

    /// The wait for the test is over and no answer came: say so in place of
    /// the running state, and give the button back.
    pub fn show_unfinished(&self) {
        self.show_summary(&unfinished());
    }

    fn show_summary(&self, summary: &Summary) {
        // Nothing to judge is said in the page's ordinary colour: dimming it
        // would make the one line the person is waiting for the hardest to
        // read.
        let (icon, class) = match summary.tone {
            Tone::Recognised => ("emblem-ok-symbolic", Some("success")),
            Tone::NotRecognised => ("dialog-warning-symbolic", Some("warning")),
            Tone::Inconclusive => ("dialog-information-symbolic", None),
            Tone::Failed => ("dialog-error-symbolic", Some("error")),
        };
        self.result_icon.set_icon_name(Some(icon));
        self.result_icon.set_css_classes(class.as_slice());
        self.result_icon.set_visible(true);
        self.say(&summary.headline, &summary.detail, class);
        self.has_result.set(true);
        self.idle();
    }

    /// Back to how the group looked before the first test. What the last
    /// test said goes off the row as well as out of sight: a hidden row
    /// still has its text, for anything that reads the tree.
    pub fn reset(&self) {
        self.result_row.set_visible(false);
        self.result_row.set_title("");
        self.result_row.set_subtitle("");
        self.has_result.set(false);
        self.idle();
    }

    fn idle(&self) {
        self.running.set(false);
        self.spinner.set_spinning(false);
        self.spinner.set_visible(false);
        self.button.set_sensitive(true);
    }

    /// Put two lines on the result row, tinted with `tone` if there is one.
    /// The row's own style classes are left alone.
    fn say(&self, headline: &str, detail: &str, tone: Option<&str>) {
        self.result_row.set_title(headline);
        self.result_row.set_subtitle(detail);
        for class in TONE_CLASSES {
            self.result_row.remove_css_class(class);
        }
        if let Some(class) = tone {
            self.result_row.add_css_class(class);
        }
        self.result_row.update_property(&[
            gtk4::accessible::Property::Label(headline),
            gtk4::accessible::Property::Description(detail),
        ]);
        self.result_row.set_visible(true);
    }
}

impl Default for RecognitionTestView {
    fn default() -> Self {
        Self::new()
    }
}
