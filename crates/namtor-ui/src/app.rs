// SPDX-License-Identifier: GPL-3.0-only
//! Application controller wiring the settings shell to the live
//! D-Bus daemon via `ProfilePresenter` and the real UI components.
//!
//! The wizard binary (`src/bin/wizard.rs`) constructs an [`AppController`]
//! inside `connect_activate` and hands it the `adw::Application`. The
//! controller owns a `Rc<RefCell<ProfilePresenter<DbusManagerClient>>>`
//! (GTK is single-threaded) and renders the three destinations — Profiles,
//! Authentication, System — plus the enrollment flow.
//!
//! The enrollment flow uses [`Shell::push_subpage`] / [`Shell::pop_subpage`]
//! for the capture and review sub-pages, wrapped in
//! [`adw::NavigationPage`] per the libadwaita 1.5 migration guide.
//!
//! # Nothing that waits for the daemon runs on the GTK thread
//!
//! Every call to the daemon can take as long as the daemon takes: it starts
//! on demand, asks a person for a password, opens a camera, loads a model,
//! waits for a capture worker or for the template store — and it may not
//! answer at all (issue #45). The window would be frozen for that time, so
//! every call is made on a worker thread and its result handed back to the
//! main loop ([`offload`]). There are three kinds:
//!
//! - **Reaching the daemon** ([`AppController::connect`],
//!   [`AppController::unlock`]): connect and handshake, then the unlock,
//!   which lasts as long as the password dialog is up. One at a time; the
//!   window says what is going on meanwhile and what came of it.
//! - **Actions** ([`AppController::act`]): everything a button does. An
//!   action runs on a copy of the presenter (see
//!   [`crate::presenter::PresenterFork`]) and the outcome replaces what the
//!   presenter knew. One at a time: while one is out, the window's controls
//!   do nothing, and are visibly off if it takes longer than a moment.
//! - **Fetches** (the scan's progress poll and its preview): asked on a
//!   timer, one of each at a time, never while an action is out, and dropped
//!   if anything changed before the answer came.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glib::ControlFlow;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::{ActionRowExt, MessageDialogExt, PreferencesGroupExt};

use crate::client::{ManagerClient, ManagerError, ManagerResult};
use crate::components::pam_services::{render_pam_services_with, ActionRunner};
use crate::components::system_status::render_system_status;
use crate::components::{
    EnrollmentViewComponent, ProfileListView, RecognitionTestView, RenameCallback,
    ReviewViewComponent, ToggleCallback,
};
use crate::dbus_client::DbusManagerClient;
use crate::presenter::{PresenterFork, ProfilePresenter};
use crate::shell::{Destination, Shell};
use crate::tr;
use crate::view_model::EnrollmentState;

type Presenter = ProfilePresenter<DbusManagerClient>;
type PresenterRc = Rc<RefCell<Presenter>>;
pub type ControllerRc = Rc<RefCell<AppController>>;

/// How the app reaches the daemon: connect to the bus and shake hands.
/// Called on a worker thread, once for the start of the app and once for
/// every Retry. [`AppController::build`] uses
/// [`DbusManagerClient::connect`]; a test hands in a fake bus.
pub type Connector = Arc<dyn Fn() -> ManagerResult<DbusManagerClient> + Send + Sync>;

/// How long the app waits for an answer that a healthy daemon gives in a
/// known time. The connection gives up by itself much later
/// ([`namtor_client::dbus_client::METHOD_TIMEOUT`]); these are for the two
/// places where the page would otherwise claim something is going on for
/// minutes after it stopped.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// For one progress poll of a scan. The daemon answers a poll from
    /// memory; one that takes this long is not coming.
    pub poll_answer: Duration,
    /// For a recognition test. The daemon ends one after about five seconds
    /// by itself, unless its camera has stopped delivering frames, in which
    /// case it may never answer.
    pub recognition_answer: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            poll_answer: Duration::from_secs(10),
            recognition_answer: Duration::from_secs(15),
        }
    }
}

pub struct AppController {
    shell: Shell,
    presenter: Option<PresenterRc>,
    profile_list: ProfileListView,
    enrollment_view: EnrollmentViewComponent,
    review_view: ReviewViewComponent,
    /// The enrollment sub-page (NavigationPage wrapping the enrollment
    /// PreferencesPage). `Some` while the enrollment flow is active.
    enrollment_nav_page: Option<adw::NavigationPage>,
    /// The review sub-page (NavigationPage wrapping the review
    /// PreferencesPage). `Some` while the review is visible.
    review_nav_page: Option<adw::NavigationPage>,
    /// Rate-limiter for screen-reader announcements of the guidance headline.
    ///
    /// `ProgressAnnouncer` documents exactly this flood — "AccessibleRole::
    /// Status triggers an AT-SPI announcement every time the label text
    /// changes" — and was written, tested, and then wired to nothing, while
    /// the capture headline carried that role and was rebuilt on every poll.
    announcer: crate::a11y::ProgressAnnouncer,
    /// The 500 ms progress poll, while one is running.
    ///
    /// Holding the id is what stops the timer multiplying. The poll used to
    /// be registered at the tail of the `Capturing` arm of `render_enrollment`
    /// with its id discarded, and its own callback calls `render_enrollment`,
    /// which re-enters that arm and registers another — while the original
    /// returns `ControlFlow::Continue` and survives. The count doubled every
    /// tick that produced progress: 2 after half a second, 1024 after five,
    /// each one issuing its own blocking D-Bus round trip on the GTK main
    /// thread. The scan page froze the app within seconds of a real scan.
    poll_source: Option<glib::SourceId>,
    /// The camera-preview refresh, while one is running (issue #47).
    ///
    /// A timer of its own because the picture has to move with the person,
    /// several times a second, and the page's numbers do not. It lives
    /// exactly as long as the poll: started with it, ended by the same
    /// change of state, removed in the same places. It draws into the
    /// picture already on the page and renders nothing.
    preview_source: Option<glib::SourceId>,
    /// "Test recognition" on the Profiles page (issue #51). Kept across
    /// renders of the page, so that a test in progress and the result of the
    /// last one survive a profile being renamed or switched off meanwhile.
    recognition_test: RecognitionTestView,
    offline: bool,
    /// How the daemon is reached. See [`Connector`].
    connector: Connector,
    patience: Patience,
    /// A connect or an unlock is under way. No second one starts meanwhile:
    /// the Retry and Unlock buttons are not on the page then, and this
    /// holds for whatever else may ask.
    reaching: bool,
    /// A connection that is made and shaken hands on, and not unlocked: the
    /// unlock was refused or could not be asked for, or the daemon has
    /// forgotten it. Unlocking again is done on this connection; the daemon
    /// knows a caller by its connection.
    locked_client: Option<Arc<DbusManagerClient>>,
    /// An action is out on a worker thread. See [`Self::act`].
    acting: bool,
    /// Takes the controls away if the action that is out has not come back
    /// after [`BUSY_AFTER`].
    busy_source: Option<glib::SourceId>,
    /// The enrollment page was left (Back) while an action was out. The
    /// session is given up when the action has come back; until then nobody
    /// knows what there is to give up.
    leave_after_action: bool,
    /// Counts up whenever what a fetch was asked about may have changed. A
    /// fetch remembers the count it was asked under, and its answer is
    /// dropped if the count has moved on.
    fetches: u64,
    /// When the progress poll that is out was asked, if one is out.
    poll_asked: Option<Instant>,
    /// Whether a preview fetch is out.
    preview_asked: bool,
    /// Counts the recognition tests started, so that the answer to one that
    /// was given up on is not taken for the answer to the next.
    recognition_run: u64,
    /// Ends the wait for the recognition test that is running.
    recognition_deadline: Option<glib::SourceId>,
}

/// How often the progress of a scan is asked for.
const POLL_EVERY: Duration = Duration::from_millis(500);

/// How often the camera preview is fetched while a scan is capturing.
const PREVIEW_REFRESH: Duration = Duration::from_millis(100);

/// How long an action may be out before the window's controls are visibly
/// taken away. Most actions are back within a few milliseconds, and greying
/// the page for those would be a flicker on every click.
const BUSY_AFTER: Duration = Duration::from_millis(250);

thread_local! {
    /// True while the controller is popping a page itself.
    ///
    /// `popped` is emitted synchronously from `pop()`, so without this the
    /// handler re-enters a `RefCell` the popping code already holds.
    static PROGRAMMATIC_POP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work` on a worker thread and hand what it returns to `done` on the
/// GTK main loop. `None` if the work did not complete.
///
/// The one way this app calls the daemon. `work` must not touch a widget;
/// `done` runs like any other main-loop callback, with nothing borrowed.
fn offload<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(Option<T>) + 'static,
) {
    glib::MainContext::default().spawn_local(async move {
        done(gio::spawn_blocking(work).await.ok());
    });
}

/// What is said of work that [`offload`] did not complete.
fn unfinished(what: &str) -> ManagerError {
    ManagerError::State(format!("{what} did not complete"))
}

/// Pop a sub-page the controller pushed, without the `popped` handler
/// treating it as the user navigating back.
fn pop_quietly(shell: &Shell) {
    PROGRAMMATIC_POP.with(|f| f.set(true));
    shell.pop_subpage();
    PROGRAMMATIC_POP.with(|f| f.set(false));
}

/// A widget callback that runs `action` on the presenter, off the GTK
/// thread, and `then` when its outcome is in.
fn on_action(
    rc: &ControllerRc,
    action: impl Fn(&mut Presenter) + Clone + Send + 'static,
    then: fn(&mut AppController, &ControllerRc),
) -> impl Fn() + 'static {
    let rc = Rc::clone(rc);
    move || {
        rc.borrow_mut().act(&rc, action.clone(), then);
    }
}

impl AppController {
    /// The app as it starts: a window that says "Connecting…", and the
    /// daemon being contacted and unlocked behind it. The caller presents
    /// the window; nothing here waits.
    pub fn build(app: &adw::Application) -> ControllerRc {
        Self::build_with(app, Arc::new(DbusManagerClient::connect))
    }

    /// [`Self::build`], reaching the daemon through `connector`.
    pub fn build_with(app: &adw::Application, connector: Connector) -> ControllerRc {
        let controller = Self::assemble(Shell::new(app), None, connector);

        // A user-driven back — the header-bar arrow, Escape, or the swipe-back
        // gesture AdwNavigationView provides by default — pops the page
        // without telling us. Nothing observed that, so the controller kept
        // `enrollment_nav_page: Some(_)` for a page no longer on the stack:
        // pressing "Enroll Face" again rendered into a detached page and
        // appeared to do nothing for the rest of the process lifetime, the
        // daemon session stayed open with the camera and IR emitter running,
        // and the progress poll kept firing because the state was still
        // Capturing.
        Self::install_pop_handler(&controller);

        controller.borrow_mut().connect(&controller);
        controller
    }

    /// Wire the `popped` handler that reconciles a user-driven back.
    ///
    /// Split out of `build` so tests can install it: every test constructs the
    /// controller with `new_offline_for_test`, which does not call `build`, so
    /// the handler — and the re-entrancy hazard it carries — had no coverage
    /// at all until this existed.
    pub fn install_pop_handler(controller: &ControllerRc) {
        let rc = Rc::clone(controller);
        let nav = controller.borrow().shell.navigation_view().clone();
        nav.connect_popped(move |_, page| {
            // A pop WE performed is already accounted for by the code that
            // performed it. Returning early here is not an optimisation:
            // `adw_navigation_view_pop()` emits `popped` SYNCHRONOUSLY, so
            // this handler runs inside `pop_subpage()`, which runs inside
            // `render_enrollment`, which the caller invoked as
            // `rc.borrow_mut().render_enrollment(&rc)`. Taking the borrow
            // here would be a second mutable borrow of a live RefCell —
            // and the release profile is `panic = "abort"`, so the app
            // would die. Pressing Save reached exactly that.
            if PROGRAMMATIC_POP.with(|f| f.get()) {
                return;
            }
            // A user-driven pop (back button, Escape, swipe) is handled on
            // the next main-loop turn, so the handler can never run inside
            // someone else's borrow either.
            let rc2 = Rc::clone(&rc);
            let page = page.clone();
            glib::idle_add_local_once(move || {
                rc2.borrow_mut().on_subpage_popped(&rc2, &page);
            });
        });
    }

    /// Test-only accessor for the shell, so a test can push a sub-page.
    #[doc(hidden)]
    pub fn shell_for_test(&self) -> &Shell {
        &self.shell
    }

    /// Test-only mutable access to the shell, so a test can drive the same
    /// `show_offline` sequence the controller performs.
    ///
    /// **This is for tests only** — not part of the production API.
    pub fn shell_for_test_mut(&mut self) -> &mut Shell {
        &mut self.shell
    }

    /// Test-only: perform a programmatic pop exactly as the render arms do,
    /// i.e. while the controller is mutably borrowed.
    #[doc(hidden)]
    pub fn pop_subpage_for_test(&mut self) {
        pop_quietly(&self.shell);
    }

    /// Test-only: how long the app waits for the answers it keeps time on.
    /// A test cannot wait the seconds the app does.
    #[doc(hidden)]
    pub fn set_patience_for_test(&mut self, patience: Patience) {
        self.patience = patience;
    }

    // -----------------------------------------------------------------------
    // Reaching the daemon: connect, unlock, and what the window shows
    // -----------------------------------------------------------------------

    /// USA-2: connect and unlock again. Wired to the Retry button of the
    /// offline page. Returns at once; the page says "Connecting…" until the
    /// daemon has answered. Does nothing while an attempt is under way.
    pub fn retry_connection(&mut self, rc: &ControllerRc) {
        self.connect(rc);
    }

    /// Reach the daemon from nothing: connect and shake hands on a worker
    /// thread, then unlock ([`Self::unlock`]).
    fn connect(&mut self, rc: &ControllerRc) {
        if self.reaching {
            return;
        }
        self.reaching = true;
        self.locked_client = None;
        self.leave_presenter();
        self.shell.show_connecting();

        let connector = Arc::clone(&self.connector);
        let rc = Rc::clone(rc);
        offload(
            move || connector(),
            move |connected| {
                let mut c = rc.borrow_mut();
                c.reaching = false;
                match connected.unwrap_or_else(|| Err(unfinished("connecting"))) {
                    Ok(client) => {
                        c.locked_client = Some(Arc::new(client));
                        c.unlock(&rc);
                    }
                    Err(err) => c.show_failure(&rc, &err),
                }
            },
        );
    }

    /// Unlock the connection there is, on a worker thread: the daemon asks
    /// for an administrator, and the call returns when the desktop's
    /// password dialog has been answered. Then read everything the pages
    /// show, on the same thread, and go online.
    ///
    /// Only ever started by something the person did — opening the app,
    /// pressing Retry or Unlock. Nothing here runs from a timer: a password
    /// dialog that comes up by itself is one nobody should answer.
    fn unlock(&mut self, rc: &ControllerRc) {
        if self.reaching {
            return;
        }
        let Some(client) = self.locked_client.clone() else {
            self.connect(rc);
            return;
        };
        self.reaching = true;
        self.shell.show_authenticating();

        let uid = current_uid();
        let rc = Rc::clone(rc);
        offload(
            move || -> ManagerResult<PresenterFork<DbusManagerClient>> {
                client.unlock()?;
                Ok(PresenterFork::new(client, uid).run(|p| {
                    p.refresh();
                }))
            },
            move |unlocked| {
                let mut c = rc.borrow_mut();
                c.reaching = false;
                match unlocked.unwrap_or_else(|| Err(unfinished("unlocking"))) {
                    Ok(fork) => c.go_online(&rc, fork.into_presenter()),
                    Err(err) => c.show_failure(&rc, &err),
                }
            },
        );
    }

    /// What the one button of a gate page does: unlock the connection there
    /// is, or make one first.
    fn retry(&mut self, rc: &ControllerRc) {
        if self.locked_client.is_some() {
            self.unlock(rc);
        } else {
            self.connect(rc);
        }
    }

    /// The daemon is reached and unlocked: show the app.
    fn go_online(&mut self, rc: &ControllerRc, presenter: Presenter) {
        self.locked_client = None;
        self.presenter = Some(Rc::new(RefCell::new(presenter)));
        self.offline = false;
        self.drop_fetches();
        self.render_all(rc);
    }

    /// Show why the app cannot be used, and what to do. Each answer the
    /// daemon has for an unlock is a page of its own; the page for "cannot be
    /// reached" used to stand in for three of them (issues #58, #60).
    ///
    /// Where the daemon is there and only the unlock is missing, the
    /// connection is kept and the button unlocks it. Otherwise it is let go
    /// and the button connects again.
    fn show_failure(&mut self, rc: &ControllerRc, err: &ManagerError) {
        let again = {
            let rc = Rc::clone(rc);
            move || rc.borrow_mut().retry(&rc)
        };
        match err {
            // Somebody decided, and the answer was no.
            ManagerError::Denied(_) => self.shell.show_locked(again),
            // Nobody could be asked.
            ManagerError::UnlockUnavailable(reason) => {
                self.shell.show_unlock_unavailable(reason, again)
            }
            // Refused at once: a request is waiting for its dialog already.
            ManagerError::State(detail) => self.shell.show_unlock_waiting(detail, again),
            // The daemon answered, and it is not the one this app was built
            // for. After the restart the page asks for, the handshake has to
            // be made again.
            ManagerError::IncompatibleVersion(detail) => {
                self.locked_client = None;
                self.shell.show_version_mismatch(detail, again)
            }
            other => {
                self.locked_client = None;
                self.shell.show_offline(&other.to_string(), again)
            }
        }
    }

    /// The daemon answered `Challenge`: it was restarted and no longer knows
    /// this window. Offer to unlock again, on the same connection. What was
    /// on the pages goes; it is read again after the unlock.
    fn lock_again(&mut self, rc: &ControllerRc) {
        let Some(presenter) = self.presenter.clone() else {
            return;
        };
        self.locked_client = Some(presenter.borrow().client_arc());
        self.leave_presenter();
        let rc = Rc::clone(rc);
        self.shell
            .show_locked_again(move || rc.borrow_mut().retry(&rc));
    }

    /// Let go of the presenter and of everything that belongs to it: timers,
    /// the enrollment pages, an action or a test whose answer is still out.
    fn leave_presenter(&mut self) {
        self.stop_polling();
        self.close_enrollment_pages();
        self.end_action();
        self.leave_after_action = false;
        self.end_recognition_wait();
        self.recognition_test.reset();
        self.presenter = None;
        self.offline = true;
    }

    /// Handle the outcome of an attempt to reach the daemon, as it would
    /// arrive from the worker thread: go online with the client, or show the
    /// page for the failure.
    ///
    /// **For tests**, which use it to put the app into a state without
    /// waiting for one. With a client it reads the daemon on the calling
    /// thread; the app itself never does that ([`Self::unlock`]).
    pub fn apply_connect_result(
        &mut self,
        rc: &ControllerRc,
        result: ManagerResult<DbusManagerClient>,
    ) {
        match result {
            Ok(client) => {
                let mut presenter = ProfilePresenter::new(client, current_uid());
                presenter.refresh();
                self.leave_presenter();
                self.go_online(rc, presenter);
            }
            Err(err) => {
                self.leave_presenter();
                self.show_failure(rc, &err);
            }
        }
    }

    /// Test-only constructor for behavioural tests: an `AppController` with
    /// no presenter, whose connector finds no daemon.
    ///
    /// **This is for tests only** — production code must use `build()`.
    pub fn new_offline_for_test(app: &adw::Application) -> ControllerRc {
        Self::assemble(Shell::new(app), None, no_daemon())
    }

    /// Put the controller together around a shell and an optional presenter.
    ///
    /// Shared by `build_with` and the two test constructors so a field added
    /// here reaches all three. They diverged once already — the test
    /// constructors are the only way most of this code is ever run, and a
    /// constructor that has drifted from `build` tests something the app
    /// does not do.
    fn assemble(
        shell: Shell,
        presenter: Option<PresenterRc>,
        connector: Connector,
    ) -> ControllerRc {
        let offline = presenter.is_none();
        Rc::new(RefCell::new(Self {
            shell,
            presenter,
            profile_list: ProfileListView::new(),
            enrollment_view: EnrollmentViewComponent::new(),
            review_view: ReviewViewComponent::new(),
            enrollment_nav_page: None,
            review_nav_page: None,
            announcer: crate::a11y::ProgressAnnouncer::new(),
            poll_source: None,
            preview_source: None,
            recognition_test: RecognitionTestView::new(),
            offline,
            connector,
            patience: Patience::default(),
            reaching: false,
            locked_client: None,
            acting: false,
            busy_source: None,
            leave_after_action: false,
            fetches: 0,
            poll_asked: None,
            preview_asked: false,
            recognition_run: 0,
            recognition_deadline: None,
        }))
    }

    /// Test-only constructor that starts *online*, with a presenter driving
    /// the given client.
    ///
    /// `AppController` is hard-wired to `ProfilePresenter<DbusManagerClient>`,
    /// so a trait mock cannot be injected; every existing test therefore used
    /// `new_offline_for_test`, where `presenter` is `None` and `render_all`
    /// returns immediately. The result was that the profile rows a user
    /// actually touches — the enable switch, the rename button — were
    /// rendered by no test and their callbacks fired by none either, on a
    /// release profile that aborts on a double `RefCell` borrow.
    ///
    /// `namtor_client::fake_bus::FakeBus` hands out a real
    /// `DbusManagerClient` over a private bus, so this closes that gap
    /// without weakening the production type.
    ///
    /// **This is for tests only** — production code must use `build()`.
    pub fn new_online_for_test(app: &adw::Application, client: DbusManagerClient) -> ControllerRc {
        let uid = current_uid();
        let presenter = Rc::new(RefCell::new(ProfilePresenter::new(client, uid)));
        presenter.borrow_mut().refresh();
        let controller = Self::assemble(Shell::new(app), Some(presenter), no_daemon());
        let rc = Rc::clone(&controller);
        controller.borrow_mut().render_all(&rc);
        Self::install_pop_handler(&controller);
        controller
    }

    /// Test-only accessor for behavioural tests.
    ///
    /// **This is for tests only** — not part of the production API.
    pub fn is_offline_for_test(&self) -> bool {
        self.offline
    }

    /// Test-only accessor for behavioural tests.
    ///
    /// **This is for tests only** — not part of the production API.
    pub fn has_presenter_for_test(&self) -> bool {
        self.presenter.is_some()
    }

    pub fn present(&self) {
        self.shell.present();
    }

    pub fn is_offline(&self) -> bool {
        self.offline
    }

    // -----------------------------------------------------------------------
    // Actions: what a button does, off the GTK thread
    // -----------------------------------------------------------------------

    /// Run `action` on the presenter, on a worker thread, and `then` on the
    /// GTK thread once the presenter has taken over what came of it.
    ///
    /// One action at a time. While one is out this returns `false` and does
    /// nothing: the press that asked for it is lost, as a press on a control
    /// that is switched off is. The controls are switched off visibly if the
    /// action is not back after [`BUSY_AFTER`]. The window itself is never
    /// held up: it repaints, moves and closes while the daemon is waited
    /// for, for as long as that takes.
    ///
    /// `then` is not run if the daemon has asked for the unlock again (the
    /// locked page is shown instead) or if the enrollment page was left
    /// meanwhile (the enrollment is given up instead).
    fn act(
        &mut self,
        rc: &ControllerRc,
        action: impl FnOnce(&mut Presenter) + Send + 'static,
        then: impl FnOnce(&mut AppController, &ControllerRc) + 'static,
    ) -> bool {
        if self.acting {
            return false;
        }
        let Some(presenter) = self.presenter.clone() else {
            return false;
        };
        let fork = presenter.borrow().fork();
        self.begin_action(rc);

        let rc = Rc::clone(rc);
        offload(
            move || fork.run(action),
            move |outcome| {
                let mut c = rc.borrow_mut();
                // The presenter this ran for was let go meanwhile, and what
                // was known about the action with it.
                if !c
                    .presenter
                    .as_ref()
                    .is_some_and(|p| Rc::ptr_eq(p, &presenter))
                {
                    return;
                }
                c.end_action();
                if let Some(outcome) = outcome {
                    presenter.borrow_mut().join(outcome);
                }
                c.drop_fetches();
                if presenter.borrow().needs_unlock() {
                    c.lock_again(&rc);
                    return;
                }
                if std::mem::take(&mut c.leave_after_action) {
                    c.cancel_enrollment(&rc);
                    return;
                }
                then(&mut c, &rc);
            },
        );
        true
    }

    /// Change the presenter in a way that asks nothing of the daemon, and
    /// say whether it was done. Not while an action is out: the action's
    /// outcome replaces the presenter's state, and the change with it.
    fn change(&mut self, change: impl FnOnce(&mut Presenter)) -> bool {
        if self.acting {
            return false;
        }
        let Some(presenter) = self.presenter.clone() else {
            return false;
        };
        change(&mut presenter.borrow_mut());
        true
    }

    fn begin_action(&mut self, rc: &ControllerRc) {
        self.acting = true;
        // Whatever a fetch that is out was asked about is being changed.
        self.drop_fetches();
        let rc = Rc::clone(rc);
        self.busy_source = Some(glib::timeout_add_local_once(BUSY_AFTER, move || {
            let mut c = rc.borrow_mut();
            // The source is gone once it has run; its id must not be
            // removed again.
            c.busy_source = None;
            if c.acting {
                c.shell.set_busy(true);
            }
        }));
    }

    fn end_action(&mut self) {
        self.acting = false;
        if let Some(id) = self.busy_source.take() {
            id.remove();
        }
        self.shell.set_busy(false);
    }

    /// Forget the fetches that are out: their answers are about a state that
    /// is being replaced.
    fn drop_fetches(&mut self) {
        self.fetches = self.fetches.wrapping_add(1);
        self.poll_asked = None;
        self.preview_asked = false;
    }

    // -----------------------------------------------------------------------
    // The enrollment pages and their timers
    // -----------------------------------------------------------------------

    /// Reconcile our state with a page the user popped themselves: forget the
    /// page, and give the enrollment behind it up so that the camera and the
    /// IR emitter stop.
    fn on_subpage_popped(&mut self, rc: &ControllerRc, page: &adw::NavigationPage) {
        let was_enrollment = self.enrollment_nav_page.as_ref().is_some_and(|p| p == page);
        let was_review = self.review_nav_page.as_ref().is_some_and(|p| p == page);
        if !was_enrollment && !was_review {
            return;
        }
        if was_enrollment {
            self.enrollment_nav_page = None;
        }
        if was_review {
            self.review_nav_page = None;
        }
        self.stop_polling();
        if self.acting {
            // What there is to give up is known when the action is back.
            self.leave_after_action = true;
        } else {
            self.cancel_enrollment(rc);
        }
    }

    /// Cancel the progress poll and the preview refresh, if they are
    /// running, and let go of the last frame shown.
    fn stop_polling(&mut self) {
        if let Some(id) = self.poll_source.take() {
            id.remove();
        }
        if let Some(id) = self.preview_source.take() {
            id.remove();
        }
        self.drop_fetches();
        self.enrollment_view.clear_preview();
    }

    /// Take the enrollment pages off the navigation stack, the one on top
    /// first.
    fn close_enrollment_pages(&mut self) {
        if self.review_nav_page.take().is_some() {
            pop_quietly(&self.shell);
        }
        if self.enrollment_nav_page.take().is_some() {
            pop_quietly(&self.shell);
        }
    }

    /// Back to the settings: the enrollment is over, saved or given up. Its
    /// pages come off the stack and its timers end.
    ///
    /// Every way out of the flow ends here. Cancel and Discard used to render
    /// the Profiles page underneath and leave the enrollment page on top,
    /// with buttons that did nothing any more (issue #67).
    fn leave_enrollment(&mut self, rc: &ControllerRc) {
        self.stop_polling();
        self.close_enrollment_pages();
        self.render_profiles(rc);
    }

    /// Give the enrollment up and go back to the settings. The daemon is
    /// told if it has a session to drop.
    fn cancel_enrollment(&mut self, rc: &ControllerRc) {
        if self.has_session() {
            self.act(
                rc,
                |p| {
                    p.cancel_enrollment_v3();
                },
                Self::leave_enrollment,
            );
        } else if self.change(|p| {
            p.cancel_enrollment_v3();
        }) {
            self.leave_enrollment(rc);
        }
    }

    /// Whether the presenter has a session with the daemon.
    fn has_session(&self) -> bool {
        self.presenter
            .as_ref()
            .is_some_and(|p| p.borrow().model().enrollment_session_v3.is_some())
    }

    /// Open the enrollment flow at the name entry. A session left over from
    /// before is dropped first.
    fn open_enrollment(&mut self, rc: &ControllerRc) {
        if self.has_session() {
            self.act(
                rc,
                |p| {
                    p.cancel_enrollment_v3();
                },
                Self::render_enrollment,
            );
        } else if self.change(|p| {
            p.cancel_enrollment_v3();
        }) {
            self.render_enrollment(rc);
        }
    }

    /// The enrollment page, pushed if it is not on the stack yet.
    fn show_enrollment_page(&mut self) {
        if self.enrollment_nav_page.is_none() {
            let nav = self.enrollment_view.navigation_page("Enroll Face");
            self.shell.push_subpage(&nav);
            self.enrollment_nav_page = Some(nav);
        }
    }

    /// Start the progress poll and the preview refresh, unless they run.
    fn ensure_scan_timers(&mut self, rc: &ControllerRc) {
        // At most one poll. See the `poll_source` field.
        if self.poll_source.is_none() {
            let rc = Rc::clone(rc);
            self.poll_source = Some(glib::timeout_add_local(POLL_EVERY, move || {
                Self::poll_tick(&rc)
            }));
        }
        // At most one preview refresh, on the same terms as the poll.
        if self.preview_source.is_none() {
            let rc = Rc::clone(rc);
            self.preview_source = Some(glib::timeout_add_local(PREVIEW_REFRESH, move || {
                Self::preview_tick(&rc)
            }));
        }
    }

    /// Whether a scan is capturing, as far as the presenter knows.
    fn is_capturing(&self) -> bool {
        self.presenter.as_ref().is_some_and(|p| {
            matches!(
                p.borrow().model().enrollment_state,
                EnrollmentState::Capturing
            )
        })
    }

    /// One turn of the progress poll: ask the daemon, on a worker thread,
    /// unless the last poll is still out or an action is.
    ///
    /// The poll never waits behind anything on the GTK thread, and never
    /// behind itself: a tick that finds a poll out asks nothing. A poll that
    /// has been out for longer than [`Patience::poll_answer`] is given up
    /// on, and the scan with it: the daemon has stopped answering.
    fn poll_tick(rc: &ControllerRc) -> ControlFlow {
        let mut c = rc.borrow_mut();
        if !c.is_capturing() {
            // Returning Break consumes the id, so it is cleared here or the
            // next scan would see a stale `Some` and never start a poll.
            c.poll_source = None;
            return ControlFlow::Break;
        }
        if c.acting {
            return ControlFlow::Continue;
        }
        let Some(presenter) = c.presenter.clone() else {
            return ControlFlow::Continue;
        };
        if let Some(asked) = c.poll_asked {
            if asked.elapsed() < c.patience.poll_answer {
                return ControlFlow::Continue;
            }
            // The id goes first: the error page ends the timers, and this
            // one is ended by the Break below.
            c.poll_source = None;
            c.drop_fetches();
            presenter.borrow_mut().fail_scan_unanswered();
            c.render_enrollment(rc);
            return ControlFlow::Break;
        }
        let Some((session, client)) = presenter.borrow().poll_request_v3() else {
            return ControlFlow::Continue;
        };
        c.poll_asked = Some(Instant::now());
        let asked_under = c.fetches;

        let rc = Rc::clone(rc);
        offload(
            move || {
                let answer = client.poll_progress_v3(&session);
                (session, answer)
            },
            move |answered| {
                let mut c = rc.borrow_mut();
                if c.fetches != asked_under {
                    return;
                }
                c.poll_asked = None;
                let (Some((session, answer)), Some(presenter)) = (answered, c.presenter.clone())
                else {
                    return;
                };
                let changed = presenter.borrow_mut().apply_poll_v3(&session, answer);
                if presenter.borrow().needs_unlock() {
                    c.lock_again(&rc);
                } else if changed {
                    c.render_enrollment(&rc);
                }
            },
        );
        ControlFlow::Continue
    }

    /// One turn of the preview refresh: fetch a frame, on a worker thread,
    /// unless the last fetch is still out or an action is.
    ///
    /// The frame goes from the reply to the picture and nowhere else. No
    /// frame, or a call that failed, leaves the picture as it is: it is the
    /// poll that notices a daemon that has gone.
    fn preview_tick(rc: &ControllerRc) -> ControlFlow {
        let mut c = rc.borrow_mut();
        if !c.is_capturing() {
            // Whatever page replaced the capture page has dropped the
            // picture already; a scan cancelled without a page being
            // rendered over it has not.
            c.preview_source = None;
            c.enrollment_view.clear_preview();
            return ControlFlow::Break;
        }
        if c.acting || c.preview_asked {
            return ControlFlow::Continue;
        }
        let Some((session, client)) = c
            .presenter
            .as_ref()
            .and_then(|p| p.borrow().preview_request_v3())
        else {
            return ControlFlow::Continue;
        };
        c.preview_asked = true;
        let asked_under = c.fetches;

        let rc = Rc::clone(rc);
        offload(
            move || client.preview_frame(&session).ok().flatten(),
            move |fetched| {
                let mut c = rc.borrow_mut();
                if c.fetches != asked_under {
                    return;
                }
                c.preview_asked = false;
                if let Some(frame) = fetched.flatten() {
                    if c.is_capturing() {
                        c.enrollment_view.show_preview(&frame);
                    }
                }
            },
        );
        ControlFlow::Continue
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    fn render_all(&mut self, rc: &ControllerRc) {
        if self.presenter.is_none() {
            return;
        }
        self.render_profiles(rc);
        self.render_auth(rc);
        self.render_system();
    }

    fn render_profiles(&mut self, rc: &ControllerRc) {
        let Some(presenter) = self.presenter.clone() else {
            return;
        };
        let model = presenter.borrow().model().clone();

        // Not "Enrolled Profiles": `ProfileListView` already titles the list
        // above this that way, so the page carried the same heading twice —
        // once over the profiles and once over the button that adds one.
        let group = adw::PreferencesGroup::builder()
            .title(tr("Add a profile"))
            .build();
        group.update_property(&[gtk4::accessible::Property::Label(&tr(
            "Add a profile group",
        ))]);

        let enroll_btn = gtk4::Button::builder()
            .label(tr("_Enroll Face"))
            .css_classes(["suggested-action"])
            .use_underline(true)
            .tooltip_text(tr("Start a new face enrollment"))
            .build();
        enroll_btn.update_property(&[
            gtk4::accessible::Property::Label(&tr("Enroll face")),
            gtk4::accessible::Property::Description(&tr("Begin the face enrollment wizard")),
        ]);

        let rc_enroll = Rc::clone(rc);
        enroll_btn.connect_clicked(move |_| {
            rc_enroll.borrow_mut().open_enrollment(&rc_enroll);
        });

        let enroll_row = adw::ActionRow::builder()
            .title(tr("Enroll a new face profile"))
            .activatable(true)
            .build();
        enroll_row.add_suffix(&enroll_btn);
        enroll_row.update_property(&[
            gtk4::accessible::Property::Label(&tr("Enroll face")),
            gtk4::accessible::Property::Description(&tr("Begin the face enrollment wizard")),
        ]);
        let rc_row = Rc::clone(rc);
        enroll_row.connect_activated(move |_| {
            rc_row.borrow_mut().open_enrollment(&rc_row);
        });
        group.add(&enroll_row);

        let on_toggle: ToggleCallback = {
            let rc_toggle = Rc::clone(rc);
            Rc::new(move |id: &str, enabled: bool| {
                let id = id.to_string();
                let mut c = rc_toggle.borrow_mut();
                let started = c.act(
                    &rc_toggle,
                    move |p| {
                        p.enable_profile(&id, enabled);
                    },
                    Self::render_profiles,
                );
                if !started {
                    // The press did nothing; the switch must not say it did.
                    c.render_profiles(&rc_toggle);
                }
            })
        };
        let on_rename: RenameCallback = {
            let rc_rename = Rc::clone(rc);
            let window = self.shell.window().clone();
            Rc::new(move |id: &str, current_name: &str| {
                // USA-10: open a rename dialog with an EntryRow pre-filled
                show_rename_dialog(&rc_rename, id, current_name, &window);
            })
        };
        let on_delete: crate::components::profile_list::DeleteCallback = {
            let rc_delete = Rc::clone(rc);
            let window = self.shell.window().clone();
            Rc::new(move |id: &str, name: &str| {
                show_delete_dialog(&rc_delete, id, name, &window);
            })
        };
        let list_group = self.profile_list.render_with_callback(
            &model,
            Some(on_toggle),
            Some(on_rename),
            Some(on_delete),
        );

        self.shell.set_profiles_content(list_group);
        self.shell.add_profiles_group(&group);

        // The test is offered when there is something to test against. With
        // no profile it could only ever answer "no profile", and a result
        // left over from before the last one was deleted would be stale.
        if model.profiles.is_empty() {
            self.end_recognition_wait();
            self.recognition_test.reset();
        } else {
            let rc_test = Rc::clone(rc);
            self.recognition_test
                .set_on_test(move || Self::start_recognition_test(&rc_test));
            self.shell.add_profiles_group(self.recognition_test.group());
        }

        if let Some(err) = &model.error {
            for g in profiles_error_groups(err) {
                self.shell.add_profiles_group(&g);
            }
        }

        self.shell.set_destination(Destination::Profiles);
    }

    /// Run one recognition test and show what came of it (issue #51).
    ///
    /// The daemon looks at the camera for up to as long as a login does, so
    /// the call is made on a worker thread and its result handed back to the
    /// main loop. Made here it would freeze the window for the length of a
    /// face scan.
    ///
    /// The wait has an end ([`Patience::recognition_answer`]). The daemon
    /// ends a test itself after about five seconds, but one whose camera has
    /// stopped delivering frames may never be answered, and the page said
    /// "Looking for your face…" for as long. An answer that comes after the
    /// wait was given up is dropped: by then the page says the test did not
    /// finish, and may be running the next one.
    ///
    /// The report goes from the reply to the result row and is not kept:
    /// it never becomes part of the presenter's model.
    fn start_recognition_test(rc: &ControllerRc) {
        let mut c = rc.borrow_mut();
        if c.recognition_test.is_running() || c.acting {
            return;
        }
        let Some((client, uid)) = c.presenter.as_ref().map(|p| {
            let p = p.borrow();
            (p.client_arc(), p.uid())
        }) else {
            return;
        };
        c.recognition_test.show_running();
        c.recognition_run = c.recognition_run.wrapping_add(1);
        let run = c.recognition_run;

        let rc_late = Rc::clone(rc);
        c.recognition_deadline = Some(glib::timeout_add_local_once(
            c.patience.recognition_answer,
            move || {
                let mut c = rc_late.borrow_mut();
                // The source is gone once it has run.
                c.recognition_deadline = None;
                if c.recognition_run == run && c.recognition_test.is_running() {
                    // Whatever arrives for this run now is too late.
                    c.recognition_run = c.recognition_run.wrapping_add(1);
                    c.recognition_test.show_unfinished();
                }
            },
        ));

        let rc_done = Rc::clone(rc);
        offload(
            move || client.test_recognition(uid),
            move |result| {
                let mut c = rc_done.borrow_mut();
                if c.recognition_run != run {
                    return;
                }
                c.end_recognition_wait();
                let result = result.unwrap_or_else(|| Err(unfinished("the test")));
                c.recognition_test.show_result(&result);
                // Locked out: the test was not run, and nothing else that
                // changes anything will be until the window has unlocked.
                if matches!(result, Err(ManagerError::Challenge(_))) {
                    c.lock_again(&rc_done);
                }
            },
        );
    }

    /// Stop waiting for the recognition test that is running, if one is: its
    /// answer is in, or will not be taken any more.
    fn end_recognition_wait(&mut self) {
        if let Some(id) = self.recognition_deadline.take() {
            id.remove();
        }
        self.recognition_run = self.recognition_run.wrapping_add(1);
    }

    fn render_auth(&mut self, rc: &ControllerRc) {
        let Some(presenter) = &self.presenter else {
            return;
        };
        // The switches change the PAM configuration through the daemon,
        // which is an action like any other.
        let run: ActionRunner<DbusManagerClient> = {
            let rc = Rc::clone(rc);
            Rc::new(move |action, then| rc.borrow_mut().act(&rc, action, move |_, _| then()))
        };
        let group = render_pam_services_with(presenter, run);
        self.shell.set_auth_content(&group);
    }

    fn render_system(&mut self) {
        let Some(presenter) = &self.presenter else {
            return;
        };
        self.shell.clear_system();
        let groups = render_system_status(presenter);
        for g in &groups {
            self.shell.add_system_group(g);
        }
    }

    fn render_enrollment(&mut self, rc: &ControllerRc) {
        let Some(presenter) = self.presenter.clone() else {
            return;
        };
        let model = presenter.borrow().model().clone();
        let on_cancel = {
            let rc = Rc::clone(rc);
            move || rc.borrow_mut().cancel_enrollment(&rc)
        };

        match model.enrollment_state.clone() {
            EnrollmentState::Setup => {
                let rc_start = Rc::clone(rc);
                let on_start = move |name: &str| {
                    let name = name.to_string();
                    rc_start.borrow_mut().act(
                        &rc_start,
                        move |p| {
                            p.start_enrollment_v3(&name);
                        },
                        Self::after_start,
                    );
                };

                self.enrollment_view
                    .render(None, true, on_start, move || {}, on_cancel);
                self.show_enrollment_page();
            }
            EnrollmentState::Capturing => {
                // Resumed from the Review page: the scan runs on the capture
                // page, so that is the page that has to be on top. Left
                // there, the Review page hid a running scan and its preview,
                // and its only way out was Back, which cancels (issue #48).
                if self.review_nav_page.take().is_some() {
                    pop_quietly(&self.shell);
                }
                let view = model.enrollment_view_v3.clone();
                let on_stop = on_action(
                    rc,
                    |p| {
                        p.stop_enrollment_v3();
                    },
                    Self::render_enrollment,
                );

                // Rate-limit the screen-reader announcement of the guidance
                // headline. The page is rebuilt on every poll, and the
                // headline carries AccessibleRole::Status, so without this
                // every redraw interrupts the screen reader.
                // Keyed on the guidance text: the page re-renders every
                // 500 ms and the throttle interval is 250 ms, so a purely
                // time-based gate was always open and never suppressed
                // anything. Re-announcing unchanged guidance on every redraw
                // is the flood.
                let headline = view
                    .as_ref()
                    .map(|v| v.guidance.label())
                    .unwrap_or_default();
                let announce = self
                    .announcer
                    .should_announce_text(&headline, Instant::now());
                self.enrollment_view.render(
                    view.as_ref(),
                    announce,
                    move |_| {},
                    on_stop,
                    on_cancel,
                );
                self.show_enrollment_page();
                self.ensure_scan_timers(rc);
            }
            EnrollmentState::Stopped => {
                // Back here from the Review page: a resume that found the
                // camera busy leaves the scan stopped, and the stopped page
                // is the one that says so. It has to be the one on top.
                if self.review_nav_page.take().is_some() {
                    pop_quietly(&self.shell);
                }
                let on_review = on_action(
                    rc,
                    |p| {
                        p.review_enrollment_v3();
                    },
                    Self::render_enrollment,
                );
                let on_resume = on_action(
                    rc,
                    |p| {
                        p.resume_enrollment_v3();
                    },
                    Self::render_enrollment,
                );

                // USA-5: pass the model error so it renders at the top
                // of the stopped view.
                self.enrollment_view.render_stopped(
                    model.enrollment_view_v3.as_ref(),
                    model.error.as_ref(),
                    model.scan_pause,
                    on_review,
                    on_resume,
                    on_cancel,
                );
                self.show_enrollment_page();
            }
            EnrollmentState::Reviewing => {
                if let Some(review) = &model.review_view_v3 {
                    let rc_save = Rc::clone(rc);
                    let on_save = move || rc_save.borrow_mut().save(&rc_save);
                    let on_resume = on_action(
                        rc,
                        |p| {
                            p.resume_enrollment_v3();
                        },
                        Self::render_enrollment,
                    );
                    let on_discard = on_action(
                        rc,
                        |p| {
                            p.discard_enrollment_v3();
                        },
                        Self::leave_enrollment,
                    );

                    self.review_view
                        .render(review, on_save, on_resume, on_discard, false);

                    if self.review_nav_page.is_none() {
                        let nav = self.review_view.navigation_page("Review");
                        self.shell.push_subpage(&nav);
                        self.review_nav_page = Some(nav);
                    }
                }
            }
            EnrollmentState::Saving => {
                // Pop review sub-page if present, show saving state on
                // the enrollment page.
                if self.review_nav_page.take().is_some() {
                    pop_quietly(&self.shell);
                }
                self.enrollment_view.render_saving();
            }
            EnrollmentState::Error(detail) => {
                // A failed scan must say what failed and offer a way out. The
                // poll stops here too, and the preview refresh with it:
                // nothing is capturing any more, and a live timer would keep
                // re-rendering this page.
                self.stop_polling();

                let rc_again = Rc::clone(rc);
                let on_dismiss = move || rc_again.borrow_mut().try_again(&rc_again);

                self.enrollment_view.render_error(
                    &detail,
                    model.error.as_ref(),
                    on_dismiss,
                    on_cancel,
                );
                self.show_enrollment_page();
            }
        }
    }

    /// The scan was asked to start: show what came of it. A name that is
    /// taken is asked about first.
    fn after_start(&mut self, rc: &ControllerRc) {
        let pending = self
            .presenter
            .as_ref()
            .and_then(|p| p.borrow().model().pending_replace.clone());
        match pending {
            // USA-3: duplicate name detected. Show a confirmation dialog
            // before replacing.
            Some(pending) => {
                let window = self.shell.window().clone();
                show_replace_dialog(rc, &pending.old_name, &window);
            }
            None => self.render_enrollment(rc),
        }
    }

    /// Save the reviewed scan as a profile.
    ///
    /// The page changes to "Saving…" before the daemon is asked, and the
    /// commit and the reading of the new profile list run as one action. It
    /// used to be a blocking `commit_profile_v3` on the GTK main thread, so
    /// the window froze for its whole duration with no spinner — and
    /// `EnrollmentState::Saving` was set and overwritten inside that one
    /// call, making the arm that renders it dead code.
    fn save(&mut self, rc: &ControllerRc) {
        let mut session = None;
        if !self.change(|p| session = p.begin_save_v3().map(|(session, _client)| session)) {
            return;
        }
        let Some(session) = session else {
            return;
        };
        self.render_enrollment(rc);
        self.act(
            rc,
            move |p| {
                let saved = p.client().commit_profile_v3(&session);
                p.finish_save_v3(saved);
            },
            Self::after_save,
        );
    }

    fn after_save(&mut self, rc: &ControllerRc) {
        let saved = self
            .presenter
            .as_ref()
            .is_some_and(|p| matches!(p.borrow().model().enrollment_state, EnrollmentState::Setup));
        if saved {
            self.leave_enrollment(rc);
        } else {
            // A failed save leaves the state Stopped (or Error) and the
            // review page still on top of the navigation stack, so the error
            // used to be written into the enrollment page *underneath* it:
            // the user stared at the unchanged Review screen and never saw
            // why the save failed. Pop the review page first so whatever
            // render_enrollment draws is the page actually on screen.
            if self.review_nav_page.take().is_some() {
                pop_quietly(&self.shell);
            }
            self.render_enrollment(rc);
        }
    }

    /// "Try Again" on the page of a scan that failed: back to the name entry.
    ///
    /// If the daemon still has the session, it is told to drop it first. A
    /// scan can fail here while the daemon's session lives on — a Stop that
    /// timed out, a poll that went unanswered — and the daemon starts no
    /// second one for the same user beside it.
    fn try_again(&mut self, rc: &ControllerRc) {
        if self.has_session() {
            self.act(
                rc,
                |p| {
                    p.cancel_enrollment_v3();
                },
                Self::render_enrollment,
            );
        } else if self.change(|p| {
            p.dismiss_v3_error();
        }) {
            self.render_enrollment(rc);
        }
    }
}

fn current_uid() -> u32 {
    nix::unistd::getuid().as_raw()
}

/// The connector of a controller that is built for a test and has no daemon
/// to reach. It finds none, and never looks at the system bus: a test that
/// pressed Retry would otherwise contact the host's daemon, start it if it
/// is installed, and raise a password dialog on the screen of whoever is
/// running the tests.
fn no_daemon() -> Connector {
    Arc::new(|| {
        Err(ManagerError::DaemonUnavailable(
            "this controller was built without a daemon to reach".into(),
        ))
    })
}

/// `parent` is required, not optional: a parentless `present()` can appear
/// detached or behind the window on several compositors, and these two were
/// the only dialogs in the crate that did not set a transient parent.
fn show_replace_dialog(rc: &ControllerRc, name: &str, parent: &adw::ApplicationWindow) {
    let dialog = adw::MessageDialog::builder()
        .heading(format!("{} '{name}'?", tr("Replace profile")))
        .body(format!(
            "{} '{name}' {}",
            tr("A profile named"),
            tr("already exists. Replace it with a new enrollment?")
        ))
        .transient_for(parent)
        .build();
    dialog.set_accessible_role(gtk4::AccessibleRole::Dialog);
    dialog.add_response("cancel", &tr("_Cancel"));
    dialog.add_response("replace", &tr("_Replace"));
    dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);

    let rc = Rc::clone(rc);
    dialog.connect_response(None, move |dlg, response| {
        let mut c = rc.borrow_mut();
        if response == "replace" {
            c.act(
                &rc,
                |p| {
                    p.confirm_replace_v3();
                },
                AppController::render_enrollment,
            );
        } else if c.change(|p| {
            p.cancel_replace();
        }) {
            c.render_enrollment(&rc);
        }
        drop(c);
        dlg.close();
    });
    dialog.present();
}

/// Render an error on the Profiles page: the condition, what happened, and
/// what to do about it.
///
/// The title and the detail used to be glued into one row title, so a failure
/// read as a single red line of whatever the daemon said — "Connection error:
/// dbus transport error: org.freedesktop.DBus.Error.UnknownInterface: ..." —
/// and the recovery steps the presenter had already worked out were thrown
/// away. The enrollment error page has shown all three all along; this is the
/// page a user reaches first.
pub fn profiles_error_groups(err: &crate::view_model::ErrorView) -> Vec<adw::PreferencesGroup> {
    let err_group = adw::PreferencesGroup::new();
    let err_row = adw::ActionRow::builder()
        .title(&err.title)
        .subtitle(&err.detail)
        .subtitle_lines(0)
        .css_classes(["error"])
        .build();
    err_row.set_accessible_role(gtk4::AccessibleRole::Alert);
    err_row.update_property(&[gtk4::accessible::Property::Description(&err.detail)]);
    err_group.add(&err_row);

    let Some(hint) = &err.recovery else {
        return vec![err_group];
    };
    let steps = adw::PreferencesGroup::builder()
        .title(tr(&hint.title))
        .build();
    for (i, step) in hint.steps.iter().enumerate() {
        let row = adw::ActionRow::builder()
            .title(format!("{}. {}", i + 1, tr(step)))
            .subtitle_lines(0)
            .build();
        row.add_css_class("property");
        steps.add(&row);
    }
    vec![err_group, steps]
}

/// Ask before deleting a profile. Deleting cannot be undone — the face has
/// to be scanned again — so the dialog opens on Cancel and the deleting
/// answer is marked destructive.
fn show_delete_dialog(
    rc: &ControllerRc,
    profile_id: &str,
    name: &str,
    parent: &adw::ApplicationWindow,
) {
    let dialog = adw::MessageDialog::builder()
        .heading(crate::tr_args("Delete profile {}?", &[name]))
        .body(tr(
            "This face will no longer be recognised. To use it again it has to be scanned \
             again. Other profiles are not affected.",
        ))
        .transient_for(parent)
        .build();
    dialog.set_accessible_role(gtk4::AccessibleRole::Dialog);
    dialog.update_property(&[gtk4::accessible::Property::Label(&tr("Delete profile"))]);

    dialog.add_response("cancel", &tr("Cancel"));
    dialog.add_response("delete", &tr("Delete"));
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");

    let rc = Rc::clone(rc);
    let profile_id = profile_id.to_string();
    dialog.connect_response(None, move |dlg, response| {
        if response == "delete" {
            let profile_id = profile_id.clone();
            rc.borrow_mut().act(
                &rc,
                move |p| {
                    p.delete_profile(&profile_id);
                },
                AppController::render_profiles,
            );
        }
        dlg.close();
    });
    dialog.present();
}

/// USA-10: Shows a rename dialog with an AdwEntryRow pre-filled with the
/// current profile name. On confirm, validates non-empty and has the
/// presenter rename the profile. On cancel, closes with no mutation.
/// Empty names show an inline error and do not close the dialog.
fn show_rename_dialog(
    rc: &ControllerRc,
    profile_id: &str,
    current_name: &str,
    parent: &adw::ApplicationWindow,
) {
    let dialog = adw::MessageDialog::builder()
        .heading(tr("Rename Profile"))
        .body(tr("Enter a new name for this profile:"))
        .transient_for(parent)
        .build();
    dialog.set_accessible_role(gtk4::AccessibleRole::Dialog);
    dialog.update_property(&[gtk4::accessible::Property::Label(&tr("Rename profile"))]);

    // Create an EntryRow for the new name input
    let entry_row = adw::EntryRow::builder()
        .title(tr("Profile _Name"))
        .use_underline(true)
        .text(current_name)
        .build();
    entry_row.update_property(&[
        gtk4::accessible::Property::Label(&tr("Profile name")),
        gtk4::accessible::Property::Description(&tr("Enter a descriptive name for this profile")),
    ]);

    // Wrap the entry row in a preferences group for proper styling
    let group = adw::PreferencesGroup::new();
    group.add(&entry_row);
    dialog.set_extra_child(Some(&group));

    dialog.add_response("cancel", &tr("Cancel"));
    dialog.add_response("rename", &tr("Rename"));
    dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("rename"));
    dialog.set_close_response("cancel");

    let rc = Rc::clone(rc);
    let profile_id = profile_id.to_string();
    dialog.connect_response(None, move |dlg, response| {
        if response == "rename" {
            let new_name = entry_row.text().to_string();
            if new_name.trim().is_empty() {
                // Show inline error - do not close dialog
                entry_row.add_css_class("error");
                return;
            }
            let profile_id = profile_id.clone();
            rc.borrow_mut().act(
                &rc,
                move |p| {
                    p.rename_profile(&profile_id, &new_name);
                },
                AppController::render_profiles,
            );
        }
        dlg.close();
    });
    dialog.present();
}
