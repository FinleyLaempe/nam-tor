// SPDX-License-Identifier: GPL-3.0-only
//! Headless presenter driving the Nam-tor management UI.
//!
//! The GTK view ([`crate::bin::wizard`]) is a thin adapter that renders
//! [`PresenterModel`] and forwards user actions to [`ProfilePresenter`]. All
//! business logic — when to show recovery guidance, when to demand a merge
//! confirmation, how to bucket quality labels — lives here so it is testable
//! without a display server.
//!
//! The presenter is a small state machine. Every public action method
//! returns the new [`PresenterModel`] so the view can diff against the
//! previous render.
//!
//! # Async dispatch
//!
//! The synchronous action methods (e.g. [`Self::refresh`], [`Self::start_enrollment`])
//! are the testable surface — they call the [`ManagerClient`] directly and
//! update the model in place. The UI shell wraps these in
//! [`Self::dispatch_async`] which spawns the call on a background thread so
//! the GTK main loop never blocks on a D-Bus round-trip. Cancellation is
//! handled via [`Self::cancel_pending`] which aborts the in-flight task.

use std::sync::Arc;

use crate::client::{
    EnrollmentProgress, EnrollmentProgressV3, ManagerClient, ManagerError, PamServiceCompatibility,
    ProfileId, SessionId, StatusReport,
};
use crate::view_model::*;

/// State machine. Constructed with any [`ManagerClient`]; the view holds one
/// of these and calls action methods in response to signal handlers.
///
/// The client is wrapped in `Arc` so async dispatch can share it across
/// threads. `C: ManagerClient + Send + Sync` is required for async use;
/// synchronous tests do not spawn threads and thus work with any `C`.
pub struct ProfilePresenter<C: ManagerClient> {
    client: Arc<C>,
    model: PresenterModel,
    /// Cached lookup of profile id → name so confirmation dialogs can show
    /// human-readable names without an extra round-trip.
    name_index: std::collections::HashMap<String, String>,
    /// The uid of the user whose profiles are being managed. Passed to v1
    /// mutation methods that require a target uid.
    uid: u32,
    /// Pending async task handle. When `Some`, an operation is in flight;
    /// [`Self::cancel_pending`] aborts it.
    pending_task: Option<glib::JoinHandle<()>>,
    /// Consecutive failed progress polls. Reset by any successful poll.
    poll_failures: u8,
    /// The session a `begin_save_v3` is currently committing, if any. Lets
    /// `finish_save_v3` discard a result whose session has since gone away.
    saving_session: Option<String>,
    /// The daemon answered `Challenge`: it no longer knows this connection
    /// as unlocked, which is what a restart of the daemon does to a window
    /// that had unlocked. Not part of the model: it is not something a page
    /// renders, it is something the app has to act on. See
    /// [`Self::needs_unlock`].
    needs_unlock: bool,
}

/// A presenter's state, detached from the GTK thread.
///
/// Every action of the presenter is a blocking call to the daemon followed by
/// bookkeeping, and the daemon may take seconds: it opens the camera, loads a
/// model, waits for the capture worker or for the store. The settings app
/// therefore runs an action on a copy: [`ProfilePresenter::fork`] on the GTK
/// thread, [`PresenterFork::run`] on a worker thread, and
/// [`ProfilePresenter::join`] back on the GTK thread, which puts the outcome
/// in place of what the presenter knew before. The action itself is the same
/// synchronous method the tests call, so there is one state machine and not a
/// second, asynchronous one beside it.
///
/// The caller runs one fork at a time and changes nothing on the presenter
/// between `fork` and `join`: whatever it changed would be overwritten.
pub struct PresenterFork<C: ManagerClient> {
    client: Arc<C>,
    model: PresenterModel,
    name_index: std::collections::HashMap<String, String>,
    uid: u32,
    poll_failures: u8,
    saving_session: Option<String>,
    needs_unlock: bool,
}

impl<C: ManagerClient> PresenterFork<C> {
    /// The state of a presenter that has done nothing yet.
    pub fn new(client: Arc<C>, uid: u32) -> Self {
        ProfilePresenter::from_arc(client, uid).fork()
    }

    /// Run a presenter action on this copy, on whatever thread this is
    /// called from, and hand the copy back with the outcome in it.
    pub fn run(self, action: impl FnOnce(&mut ProfilePresenter<C>)) -> Self {
        let mut presenter = self.into_presenter();
        action(&mut presenter);
        presenter.fork()
    }

    /// A presenter with this state.
    pub fn into_presenter(self) -> ProfilePresenter<C> {
        ProfilePresenter {
            client: self.client,
            model: self.model,
            name_index: self.name_index,
            uid: self.uid,
            pending_task: None,
            poll_failures: self.poll_failures,
            saving_session: self.saving_session,
            needs_unlock: self.needs_unlock,
        }
    }
}

impl<C: ManagerClient> ProfilePresenter<C> {
    /// Construct a presenter for `uid` backed by `client`.
    pub fn new(client: C, uid: u32) -> Self {
        Self::from_arc(Arc::new(client), uid)
    }

    /// Construct a presenter from an already-shared `Arc<C>`. Tests use this
    /// to share a single fake across multiple presenter instances (simulating
    /// reconnect).
    pub fn from_arc(client: Arc<C>, uid: u32) -> Self {
        Self {
            client,
            model: PresenterModel::default(),
            name_index: std::collections::HashMap::new(),
            uid,
            pending_task: None,
            poll_failures: 0,
            saving_session: None,
            needs_unlock: false,
        }
    }

    /// A copy of this presenter's state to run an action on, off the GTK
    /// thread. See [`PresenterFork`].
    pub fn fork(&self) -> PresenterFork<C> {
        PresenterFork {
            client: Arc::clone(&self.client),
            model: self.model.clone(),
            name_index: self.name_index.clone(),
            uid: self.uid,
            poll_failures: self.poll_failures,
            saving_session: self.saving_session.clone(),
            needs_unlock: self.needs_unlock,
        }
    }

    /// Take over the outcome of an action that ran on a fork.
    pub fn join(&mut self, fork: PresenterFork<C>) {
        self.client = fork.client;
        self.model = fork.model;
        self.name_index = fork.name_index;
        self.uid = fork.uid;
        self.poll_failures = fork.poll_failures;
        self.saving_session = fork.saving_session;
        self.needs_unlock = fork.needs_unlock;
    }

    /// Whether the daemon has asked for the unlock again.
    ///
    /// True after any call was answered with `Challenge`: the daemon was
    /// restarted and has forgotten that this connection unlocked it. What
    /// was asked for was not done, a scan that was running is gone with the
    /// daemon that ran it, and nothing that changes anything will work until
    /// the connection has unlocked again. The app shows the locked page;
    /// [`Self::unlocked`] is called when its button has worked.
    pub fn needs_unlock(&self) -> bool {
        self.needs_unlock
    }

    /// The connection has unlocked again: forget the challenge and what it
    /// left on the page.
    pub fn unlocked(&mut self) {
        self.needs_unlock = false;
        self.model.error = None;
    }

    /// The daemon answered `Challenge`. Whatever scan there was belonged to
    /// the daemon that is gone, so it ends here as well.
    fn locked_out(&mut self) {
        self.needs_unlock = true;
        self.end_scan();
    }

    /// Forget the scan: no session, nothing of it left to render.
    fn end_scan(&mut self) {
        self.model.enrollment_state = EnrollmentState::Setup;
        self.model.enrollment_session_v3 = None;
        self.model.enrollment_view_v3 = None;
        self.model.review_view_v3 = None;
        self.model.scan_pause = None;
        self.saving_session = None;
        self.poll_failures = 0;
    }

    /// The uid being managed.
    pub fn uid(&self) -> u32 {
        self.uid
    }

    pub fn model(&self) -> &PresenterModel {
        &self.model
    }

    /// Borrow the underlying client (e.g. for direct test assertions).
    pub fn client(&self) -> &C {
        &self.client
    }

    /// Clone the `Arc` to the client — used by async dispatch to share the
    /// client across threads.
    pub fn client_arc(&self) -> Arc<C> {
        Arc::clone(&self.client)
    }

    /// True when an async operation is in flight.
    pub fn is_busy(&self) -> bool {
        self.pending_task.is_some()
    }

    /// Abort the in-flight async task, if any. The model is left in its
    /// current state; the caller may call [`Self::dismiss_error`] or
    /// [`Self::refresh`] afterwards.
    pub fn cancel_pending(&mut self) {
        if let Some(handle) = self.pending_task.take() {
            handle.abort();
        }
        self.model.is_loading = false;
    }

    // -----------------------------------------------------------------------
    // Sync action methods (testable surface)
    // -----------------------------------------------------------------------

    /// Refresh profile list, status, PAM services, and protection status.
    /// Idempotent; the view calls it on activate and after any mutating
    /// action. On reconnect this restores the full UI state.
    pub fn refresh(&mut self) -> &PresenterModel {
        self.model.error = None;
        self.model.is_loading = true;

        if let Err(err) = self.reload_profiles() {
            self.set_error(&err);
            // A daemon that is gone is not asked four more things. Each
            // would be waited for as long as the connection waits for an
            // answer, with the window's controls off meanwhile.
            if daemon_is_gone(&err) {
                self.model.status = None;
                self.model.is_loading = false;
                self.model.system = Some(SystemView {
                    daemon_running: false,
                    camera: crate::supported_camera_presence(),
                    models_loaded: false,
                    protection: ProtectionView::default(),
                });
                return &self.model;
            }
        }

        // GetStatus determines daemon readiness. We call it once and reuse
        // the result for status, readiness, and emitter-armed.
        let status_result = self.client.get_status();
        match &status_result {
            Ok(StatusReport { emitter_armed, .. }) => {
                self.model.emitter_armed_warning = *emitter_armed;
            }
            Err(err) if self.model.error.is_none() => self.set_error(err),
            Err(_) => {}
        }
        self.model.status = status_result.ok();
        self.model.is_loading = false;

        // Compose the sub-destinations so a single refresh() restores the
        // full UI state (PAM inventory + system status).
        self.refresh_pam_services();
        self.refresh_system_status();
        &self.model
    }

    /// Read the profile list again, and nothing else.
    fn reload_profiles(&mut self) -> Result<(), ManagerError> {
        let list = self.client.list_profiles()?;
        self.name_index.clear();
        for row in &list {
            self.name_index.insert(row.id.clone(), row.name.clone());
        }
        self.model.profiles = list.into_iter().map(ProfileRowView::from_info).collect();
        Ok(())
    }

    /// A change to a profile failed: say why, and show the profiles as they
    /// are now.
    ///
    /// The list on the page is from before the attempt, and the failure may
    /// be that it was out of date: a profile deleted from a terminal while
    /// the page was open stayed listed, with a delete button that could only
    /// fail again. Not `refresh`, which would take the error off the page
    /// before anybody had read it; and a list that cannot be read now leaves
    /// the one there is. A daemon that is gone is not asked: it would not
    /// answer this either, and would be waited for as long again.
    fn profile_change_failed(&mut self, err: &ManagerError) {
        self.set_error(err);
        if !daemon_is_gone(err) {
            let _ = self.reload_profiles();
        }
    }

    /// Refresh the PAM service inventory and categorize them for the simplified view.
    pub fn refresh_pam_services(&mut self) -> &PresenterModel {
        match self.client.list_pam_services() {
            Ok(services) => {
                let rows: Vec<PamServiceRowView> = services
                    .into_iter()
                    .map(PamServiceRowView::from_info)
                    .collect();

                let mut auth_view = AuthenticationView::default();
                let mut safe = Vec::new();
                let mut risky = Vec::new();
                let mut unsupported = Vec::new();

                for row in &rows {
                    match row.compatibility {
                        PamServiceCompatibility::Safe => safe.push(row.clone()),
                        PamServiceCompatibility::Risky => risky.push(row.clone()),
                        PamServiceCompatibility::Unsupported => unsupported.push(row.clone()),
                    }
                }

                auth_view.recommended_service =
                    safe.iter().find(|s| s.id == "gdm-password").cloned();

                auth_view.safe_services = safe;
                auth_view.risky_services = risky;
                auth_view.unsupported_services = unsupported;

                self.model.authentication = Some(auth_view);
                self.model.pam_services = rows;
            }
            Err(err) if self.model.error.is_none() => self.set_error(&err),
            Err(_) => {}
        }
        &self.model
    }

    /// Toggle a PAM service from the simplified view.
    pub fn toggle_pam_service(&mut self, id: &str, enabled: bool) -> &PresenterModel {
        self.request_pam_toggle(id, enabled)
    }

    /// Refresh daemon, camera, and model status for the system destination.
    pub fn refresh_system_status(&mut self) -> &PresenterModel {
        let daemon_reachable = self.client.get_status().is_ok();
        let protection = self.client.get_protection_status();

        self.model.system = Some(SystemView {
            daemon_running: daemon_reachable,
            // Probed locally. The wire has no readiness method, so this was
            // `daemon_reachable` — the System page told a user with no camera
            // that their camera was detected.
            camera: crate::supported_camera_presence(),
            // Sound: the daemon validates its models and spawns the worker
            // before it binds the socket, so a reachable daemon has them.
            models_loaded: daemon_reachable,
            protection: if let Ok(p) = protection {
                ProtectionView::from_status(&p, self.model.emitter_armed_warning)
            } else {
                ProtectionView::default()
            },
        });
        &self.model
    }

    /// Start a new enrollment session. Replaces the old two-step
    /// `create_profile` + `start_enrollment` with a single
    /// `StartEnrollment(uid, name)` call that matches the daemon contract.
    pub fn start_enrollment(&mut self, name: &str) -> &PresenterModel {
        self.model.error = None;
        self.model.message = None;

        if name.trim().is_empty() {
            self.model.error = Some(ErrorView {
                title: "Invalid name".into(),
                detail: "Profile name cannot be empty".into(),
                recovery: None,
            });
            return &self.model;
        }

        if name.len() > 64 {
            self.model.error = Some(ErrorView {
                title: "Invalid name".into(),
                detail: "Profile name is too long (max 64 characters)".into(),
                recovery: None,
            });
            return &self.model;
        }

        if self.name_index.values().any(|n| n == name) {
            self.model.error = Some(ErrorView {
                title: "Duplicate name".into(),
                detail: format!("A profile named '{name}' already exists"),
                recovery: None,
            });
            return &self.model;
        }

        match self.client.start_enrollment(self.uid, name) {
            Ok(session) => match self.client.poll_progress(&session) {
                Ok(Some(progress)) => {
                    self.model.enrollment = Some(EnrollmentView::from_progress(progress));
                }
                Ok(None) => {
                    // No signal yet; show an initial enrollment view.
                    self.model.enrollment = Some(EnrollmentView {
                        session_id: session.0.clone(),
                        frames_captured: 0,
                        quality: QualityView::from_label(crate::client::QualityLabel::Low),
                        coverage_percent: 0,
                    });
                }
                Err(err) => self.set_error(&err),
            },
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    /// Poll the latest enrollment progress. The view calls this on a timer
    /// (e.g. every 500 ms) while `model.enrollment` is `Some`.
    pub fn poll_progress(&mut self) -> &PresenterModel {
        let Some(enrollment) = self.model.enrollment.clone() else {
            return &self.model;
        };
        let session = SessionId(enrollment.session_id);
        match self.client.poll_progress(&session) {
            Ok(Some(progress)) => {
                self.model.enrollment = Some(EnrollmentView::from_progress(progress));
            }
            Ok(None) => {}
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    /// Request a review of the in-flight enrollment. Fetches the latest
    /// progress and stages it in `model.review`.
    pub fn request_review(&mut self) -> &PresenterModel {
        let Some(enrollment) = self.model.enrollment.clone() else {
            return &self.model;
        };
        let session_id = enrollment.session_id.clone();
        let session = SessionId(session_id.clone());
        match self.client.poll_progress(&session) {
            Ok(Some(EnrollmentProgress {
                coverage_percent,
                quality,
                frames_captured,
                ..
            })) => {
                self.model.review = Some(ReviewView {
                    profile_id: session_id,
                    needs_reenroll: matches!(quality, crate::client::QualityLabel::Low),
                    quality_label: quality.as_str().into(),
                    coverage_percent,
                    frames_captured,
                })
            }
            Ok(None) => {
                self.model.review = Some(ReviewView {
                    profile_id: session_id,
                    needs_reenroll: false,
                    quality_label: enrollment.quality.label.clone(),
                    coverage_percent: enrollment.coverage_percent,
                    frames_captured: enrollment.frames_captured,
                })
            }
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    /// Commit the in-flight enrollment to a persistent profile. This calls
    /// `CommitProfile(session)` on the daemon, which writes the template to
    /// the encrypted store. On success the enrollment view is cleared and
    /// the profile list is refreshed so the new profile appears. On failure
    /// the enrollment view is also cleared (the daemon removes the session
    /// regardless of outcome) and the error is surfaced.
    pub fn commit_profile(&mut self) -> &PresenterModel {
        let Some(enrollment) = self.model.enrollment.clone() else {
            return &self.model;
        };
        let session = SessionId(enrollment.session_id);
        match self.client.commit_profile(&session) {
            Ok(profile_id) => {
                self.model.enrollment = None;
                self.model.review = None;
                self.model.message = Some(format!("Enrollment complete — profile {profile_id}"));
                self.refresh();
            }
            Err(err) => {
                self.model.enrollment = None;
                self.model.review = None;
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// Retry enrollment from scratch — clears the review and returns to the
    /// capture phase.
    pub fn retry_enrollment(&mut self) -> &PresenterModel {
        self.model.review = None;
        &self.model
    }

    /// Cancel an in-flight enrollment. The presenter clears local state and
    /// asks the daemon to clean up its side.
    pub fn cancel_enrollment(&mut self) -> &PresenterModel {
        let Some(enrollment) = self.model.enrollment.clone() else {
            return &self.model;
        };
        let session = SessionId(enrollment.session_id);
        match self.client.cancel_enrollment(&session) {
            Ok(()) => {
                self.model.enrollment = None;
                self.model.review = None;
                self.model.message = Some("Enrollment cancelled".into());
            }
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    // -----------------------------------------------------------------------
    // v3 enrollment lifecycle (org.namtor.Manager3)
    // -----------------------------------------------------------------------

    /// v3: Start a new enrollment session. Transitions to Capturing on
    /// success. Validates the profile name before calling the daemon.
    pub fn start_enrollment_v3(&mut self, name: &str) -> &PresenterModel {
        self.model.error = None;
        self.model.message = None;

        if self.model.enrollment_state == EnrollmentState::Capturing
            || self.model.enrollment_state == EnrollmentState::Saving
        {
            self.model.error = Some(ErrorView {
                title: "Enrollment in progress".into(),
                detail: "An enrollment is already active".into(),
                recovery: None,
            });
            return &self.model;
        }

        if name.trim().is_empty() {
            self.model.enrollment_state = EnrollmentState::Error("Name cannot be empty".into());
            self.model.error = Some(ErrorView {
                title: "Invalid name".into(),
                detail: "Profile name cannot be empty".into(),
                recovery: None,
            });
            return &self.model;
        }

        if name.len() > 64 {
            self.model.enrollment_state = EnrollmentState::Error("Name too long".into());
            self.model.error = Some(ErrorView {
                title: "Invalid name".into(),
                detail: "Profile name is too long (max 64 characters)".into(),
                recovery: None,
            });
            return &self.model;
        }

        // USA-3: duplicate-name check. If the name matches an existing
        // profile, stage a `PendingReplace` so the UI can prompt the user
        // to confirm overwriting the old profile (not a silent duplicate).
        if self.name_index.values().any(|n| n == name) {
            let existing_id = self
                .name_index
                .iter()
                .find(|(_, n)| n.as_str() == name)
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
            self.model.pending_replace = Some(PendingReplace {
                id: existing_id,
                old_name: name.to_string(),
                new_name: name.to_string(),
            });
            self.model.error = Some(ErrorView {
                title: "Duplicate name".into(),
                detail: format!("A profile named '{name}' already exists. Replace it?"),
                recovery: None,
            });
            return &self.model;
        }

        match self.client.start_enrollment_v3(self.uid, name) {
            Ok(session) => {
                self.model.enrollment_state = EnrollmentState::Capturing;
                self.model.enrollment_session_v3 = Some(session.0.clone());
                self.model.review_view_v3 = None;
                self.model.scan_pause = None;
                self.model.enrollment_view_v3 = Some(EnrollmentViewV3 {
                    phase: "capturing".into(),
                    quality_percent: 0,
                    diversity_percent: 0,
                    frames_seen: 0,
                    frames_accepted: 0,
                    frames_rejected: 0,
                    quality_bucket: 0,
                    guidance: crate::client::Guidance::Capturing.into(),
                });
            }
            Err(err) => {
                self.model.enrollment_state = EnrollmentState::Error(err.to_string());
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// Consecutive failed polls tolerated before the scan is failed. At the
    /// 500 ms poll interval this is about a second and a half of silence —
    /// long enough to ride out a dropped D-Bus call, short enough that a dead
    /// daemon is reported while the user is still looking at the screen.
    const MAX_POLL_FAILURES: u8 = 3;

    /// Poll the scan's progress once: ask the daemon, and take in what it
    /// said. Returns whether the page has to be rendered again.
    ///
    /// The synchronous path, for tests. The app asks on a worker thread and
    /// goes through the same two halves, [`Self::poll_request_v3`] and
    /// [`Self::apply_poll_v3`].
    pub fn poll_progress_v3(&mut self) -> bool {
        let Some(session) = self.model.enrollment_session_v3.clone() else {
            return false;
        };
        if self.model.enrollment_state != EnrollmentState::Capturing {
            return true;
        }
        let result = self.client.poll_progress_v3(&session);
        self.apply_poll_v3(&session, result)
    }

    /// What a progress poll needs, to be made off the GTK thread: the session
    /// to ask about and the client to ask. `None` when no scan is capturing.
    pub fn poll_request_v3(&self) -> Option<(String, Arc<C>)> {
        let session = self.model.enrollment_session_v3.clone()?;
        (self.model.enrollment_state == EnrollmentState::Capturing)
            .then(|| (session, Arc::clone(&self.client)))
    }

    /// Take in the answer to a progress poll of `session`. Returns whether
    /// the page has to be rendered again.
    ///
    /// An answer for a scan that is not the one capturing now changes
    /// nothing: it was asked for before the scan was stopped, cancelled or
    /// replaced, and arrived after.
    pub fn apply_poll_v3(
        &mut self,
        session: &str,
        result: Result<Option<EnrollmentProgressV3>, ManagerError>,
    ) -> bool {
        if self.model.enrollment_session_v3.as_deref() != Some(session)
            || self.model.enrollment_state != EnrollmentState::Capturing
        {
            return false;
        }
        match result {
            Ok(Some(progress)) => {
                self.poll_failures = 0;
                self.model.enrollment_view_v3 = Some(EnrollmentViewV3::from_progress(&progress));
                // The daemon stopped the capture by itself: nobody had asked
                // about the scan for a few seconds (issue #57). The scan is
                // stopped, then, and can be resumed or reviewed like one the
                // person stopped. Copying the word into the view and staying
                // in `Capturing` left a page with frozen numbers, no preview
                // and a Stop button.
                if progress.phase == "stopped" {
                    self.model.enrollment_state = EnrollmentState::Stopped;
                    self.model.scan_pause = Some(ScanPause::Unwatched);
                }
                true
            }
            // A successful call with nothing new is still a live daemon.
            Ok(None) => {
                self.poll_failures = 0;
                false
            }
            // Not a call to ride out: the daemon was restarted, and it asks
            // for the unlock before it says that the session is gone too.
            Err(ManagerError::Challenge(_)) => {
                self.locked_out();
                true
            }
            // A failed poll is not progress. `Err(_) => true` discarded the
            // error and reported "re-render", so the page redrew the last
            // frozen numbers forever: a daemon that died mid-scan looked
            // exactly like a scan that had stopped improving, with no error,
            // no state change and nothing to act on.
            //
            // One transient failure is not fatal — D-Bus can drop a call
            // while the daemon is busy — so a short run is tolerated before
            // the scan is failed.
            Err(err) => {
                self.poll_failures = self.poll_failures.saturating_add(1);
                if self.poll_failures >= Self::MAX_POLL_FAILURES {
                    self.model.enrollment_state = EnrollmentState::Error(err.to_string());
                    self.set_error(&err);
                    return true;
                }
                false
            }
        }
    }

    /// The camera preview for the scan in progress (issue #47): what the
    /// camera sees, for the capture page to show. `None` when there is no
    /// frame to show, which is whenever no scan is capturing.
    ///
    /// A fetch that fails is `None` as well, and changes nothing here. The
    /// progress poll is what notices a daemon that has gone and fails the
    /// scan; the preview runs five times as often and must not race it to an
    /// error state.
    ///
    /// The frame is returned and not kept: it never becomes part of the
    /// [`PresenterModel`], which is cloned on every render and serializable.
    pub fn preview_frame_v3(&self) -> Option<crate::client::PreviewFrame> {
        let (session, client) = self.preview_request_v3()?;
        client.preview_frame(&session).ok().flatten()
    }

    /// What fetching the preview needs, to be done off the GTK thread: the
    /// session whose picture it is and the client to ask. `None` when no
    /// scan is capturing.
    pub fn preview_request_v3(&self) -> Option<(SessionId, Arc<C>)> {
        let session = self.model.enrollment_session_v3.clone()?;
        (self.model.enrollment_state == EnrollmentState::Capturing)
            .then(|| (SessionId(session), Arc::clone(&self.client)))
    }

    /// The daemon has not answered a progress poll for longer than a healthy
    /// daemon takes. The scan is failed, with the daemon named as the
    /// reason, instead of the page showing its last numbers until the
    /// connection gives up minutes later.
    pub fn fail_scan_unanswered(&mut self) -> &PresenterModel {
        if self.model.enrollment_state == EnrollmentState::Capturing {
            let err = ManagerError::DaemonUnavailable(
                "the daemon has stopped answering during the scan".into(),
            );
            self.model.enrollment_state = EnrollmentState::Error(err.to_string());
            self.set_error(&err);
        }
        &self.model
    }

    /// v3: Handle a progress signal from the daemon. Ignores stale signals
    /// (session id does not match the active session). The view calls this
    /// from a glib idle callback after receiving the D-Bus signal.
    pub fn on_progress_v3(&mut self, progress: &EnrollmentProgressV3) -> &PresenterModel {
        let Some(active) = &self.model.enrollment_session_v3 else {
            return &self.model;
        };
        if progress.session != *active {
            return &self.model;
        }
        if self.model.enrollment_state != EnrollmentState::Capturing {
            return &self.model;
        }
        self.model.enrollment_view_v3 = Some(EnrollmentViewV3::from_progress(progress));
        &self.model
    }

    /// v3: Stop the active enrollment. Transitions to Stopped.
    pub fn stop_enrollment_v3(&mut self) -> &PresenterModel {
        let Some(session) = self.model.enrollment_session_v3.clone() else {
            return &self.model;
        };
        if self.model.enrollment_state != EnrollmentState::Capturing {
            return &self.model;
        }
        match self.client.stop_enrollment_v3(&session) {
            Ok(()) => {
                self.model.enrollment_state = EnrollmentState::Stopped;
                if let Some(view) = &mut self.model.enrollment_view_v3 {
                    view.phase = "stopped".into();
                }
            }
            Err(err) => {
                self.model.enrollment_state = EnrollmentState::Error(err.to_string());
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// v3: Fetch a review snapshot for the stopped enrollment. Transitions
    /// to Reviewing.
    pub fn review_enrollment_v3(&mut self) -> &PresenterModel {
        let Some(session) = self.model.enrollment_session_v3.clone() else {
            return &self.model;
        };
        if self.model.enrollment_state != EnrollmentState::Stopped {
            return &self.model;
        }
        match self.client.review_enrollment_v3(&session) {
            Ok(review) => {
                self.model.review_view_v3 = Some(ReviewViewV3::from_review(&review));
                self.model.enrollment_state = EnrollmentState::Reviewing;
                self.model.scan_pause = None;
            }
            Err(err) => {
                self.model.enrollment_state = EnrollmentState::Error(err.to_string());
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// v3: Resume capture from the stopped state. Transitions back to
    /// Capturing.
    ///
    /// A stopped scan has given the camera up, so the daemon may find it
    /// taken (a face login that is under way) and refuse with `CameraBusy`.
    /// It keeps the session then, stopped and reviewable, and so does this:
    /// the scan is `Stopped`, the reason is on the page, and the same Resume
    /// works once the camera is free.
    pub fn resume_enrollment_v3(&mut self) -> &PresenterModel {
        let Some(session) = self.model.enrollment_session_v3.clone() else {
            return &self.model;
        };
        if self.model.enrollment_state != EnrollmentState::Stopped
            && self.model.enrollment_state != EnrollmentState::Reviewing
        {
            return &self.model;
        }
        // Whatever the last attempt complained of is asked about anew.
        self.model.error = None;
        match self.client.resume_enrollment_v3(&session) {
            Ok(()) => {
                self.model.enrollment_state = EnrollmentState::Capturing;
                self.model.review_view_v3 = None;
                self.model.scan_pause = None;
                if let Some(view) = &mut self.model.enrollment_view_v3 {
                    view.phase = "capturing".into();
                }
            }
            // The stopped page, from the Review page as well: that is where
            // the reason is shown and where Resume is offered again.
            Err(err @ ManagerError::CameraBusy(_)) => {
                self.model.enrollment_state = EnrollmentState::Stopped;
                self.model.review_view_v3 = None;
                self.set_error(&err);
            }
            Err(err) => {
                self.model.enrollment_state = EnrollmentState::Error(err.to_string());
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// v3: Commit the enrollment to a persistent profile. Transitions to
    /// Saving, then back to Setup (profile list) on success.
    pub fn save_profile_v3(&mut self) -> &PresenterModel {
        let Some((session, client)) = self.begin_save_v3() else {
            return &self.model;
        };
        // The synchronous path, kept so tests can drive a save in one call.
        // The UI uses `begin_save_v3` + `finish_save_v3` with the commit on a
        // worker thread; both go through the same two halves, so there is one
        // state machine rather than two that can drift.
        let result = client.commit_profile_v3(&session);
        self.finish_save_v3(result);
        &self.model
    }

    /// Start a save: validate, enter [`EnrollmentState::Saving`], and hand
    /// back what a worker thread needs to do the blocking commit.
    ///
    /// `Saving` used to be unobservable. `save_profile_v3` set it and then
    /// made the blocking `commit_profile_v3` call on the GTK main thread,
    /// overwriting the state before returning — so the arm rendering it was
    /// dead code and the window simply froze for the length of the commit,
    /// with no spinner and no indication anything was happening.
    ///
    /// Returns `None` when a save cannot start (no session, wrong state, or
    /// one already in flight).
    pub fn begin_save_v3(&mut self) -> Option<(String, Arc<C>)> {
        let session = self.model.enrollment_session_v3.clone()?;
        // Remembered so `finish_save_v3` can tell whether the result it is
        // holding still belongs to the session the model is on.
        self.saving_session = Some(session.clone());
        if self.model.enrollment_state != EnrollmentState::Reviewing
            && self.model.enrollment_state != EnrollmentState::Stopped
        {
            return None;
        }
        self.model.enrollment_state = EnrollmentState::Saving;
        self.model.is_loading = true;
        self.model.error = None;
        Some((session, Arc::clone(&self.client)))
    }

    /// Apply the outcome of the commit started by [`Self::begin_save_v3`].
    pub fn finish_save_v3(
        &mut self,
        result: Result<crate::client::ProfileId, ManagerError>,
    ) -> &PresenterModel {
        let expected = self.saving_session.take();
        self.model.is_loading = false;

        // Drop a result for a save that is no longer the one in progress.
        //
        // The commit runs on a worker thread, and the user can press Back
        // while it is in flight — which cancels the enrollment and returns the
        // model to Setup with no session. Applying the result anyway dragged
        // the presenter back out of Setup into Stopped with no session, where
        // Review and Save are both no-ops and only Cancel escapes; or, on a
        // late success, announced "Enrollment complete" for an enrollment the
        // user had cancelled.
        if expected.is_none() || expected != self.model.enrollment_session_v3 {
            if !matches!(self.model.enrollment_state, EnrollmentState::Saving) {
                return &self.model;
            }
            // Still Saving but for a different session: leave the state
            // machine to whoever owns it now.
            self.model.enrollment_state = EnrollmentState::Stopped;
            return &self.model;
        }
        match result {
            Ok(profile_id) => {
                self.end_scan();
                self.model.message = Some(format!("Enrollment complete — profile {profile_id}"));
                self.refresh();
            }
            Err(err) => {
                self.model.enrollment_state = EnrollmentState::Stopped;
                self.set_error(&err);
            }
        }
        &self.model
    }

    /// v3: Discard the enrollment. Cancels on the daemon side and returns
    /// to the profile list.
    pub fn discard_enrollment_v3(&mut self) -> &PresenterModel {
        let Some(session) = self.model.enrollment_session_v3.clone() else {
            self.model.enrollment_state = EnrollmentState::Setup;
            return &self.model;
        };
        self.cancel_on_the_daemon(&session);
        self.end_scan();
        self.model.message = Some("Enrollment discarded".into());
        &self.model
    }

    /// v3: Cancel from any state. Same as discard but may be called from
    /// any enrollment state (including Error).
    pub fn cancel_enrollment_v3(&mut self) -> &PresenterModel {
        if let Some(session) = self.model.enrollment_session_v3.clone() {
            self.cancel_on_the_daemon(&session);
        }
        self.end_scan();
        self.model.error = None;
        &self.model
    }

    /// Tell the daemon to drop `session`. Whether it did changes nothing
    /// here: the scan is given up either way, and a daemon that is gone has
    /// dropped it already. One answer is kept, though: a challenge says the
    /// daemon was restarted and wants the unlock again, and the next thing
    /// the person tries would only run into it.
    fn cancel_on_the_daemon(&mut self, session: &str) {
        if let Err(ManagerError::Challenge(_)) = self.client.cancel_enrollment_v3(session) {
            self.needs_unlock = true;
        }
    }

    /// v3: Dismiss the error state and return to Setup so the user can
    /// start again.
    pub fn dismiss_v3_error(&mut self) -> &PresenterModel {
        if matches!(self.model.enrollment_state, EnrollmentState::Error(_)) {
            self.end_scan();
            self.model.error = None;
        }
        &self.model
    }

    /// Stage a merge for confirmation. The view shows a confirmation dialog
    /// and only calls [`Self::confirm_merge`] if the user accepts.
    pub fn request_merge(&mut self, src_id: &str, dst_id: &str) -> &PresenterModel {
        self.model.error = None;
        if src_id == dst_id {
            self.model.error = Some(ErrorView {
                title: "Invalid merge".into(),
                detail: "Cannot merge a profile with itself".into(),
                recovery: None,
            });
            return &self.model;
        }
        let src_name = self.name_index.get(src_id).cloned();
        let dst_name = self.name_index.get(dst_id).cloned();
        match (src_name, dst_name) {
            (Some(src_name), Some(dst_name)) => {
                self.model.pending_merge = Some(PendingMerge {
                    src_id: src_id.into(),
                    src_name,
                    dst_id: dst_id.into(),
                    dst_name,
                });
            }
            _ => {
                self.model.error = Some(ErrorView {
                    title: "Cannot stage merge".into(),
                    detail: "source or destination profile not found".into(),
                    recovery: None,
                });
            }
        }
        &self.model
    }

    pub fn confirm_merge(&mut self) -> &PresenterModel {
        let Some(pending) = self.model.pending_merge.clone() else {
            return &self.model;
        };
        let src = ProfileId(pending.src_id);
        let dst = ProfileId(pending.dst_id);
        match self.client.merge_profiles(self.uid, &src, &dst) {
            Ok(()) => {
                self.model.pending_merge = None;
                self.model.message = Some(format!(
                    "Merged '{}' into '{}'",
                    pending.src_name, pending.dst_name
                ));
                self.refresh();
            }
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    pub fn cancel_merge(&mut self) -> &PresenterModel {
        self.model.pending_merge = None;
        &self.model
    }

    /// Stage a replace (overwrite) for confirmation. `name` is the new
    /// display name the re-enrolled profile will keep.
    pub fn request_replace(&mut self, id: &str, new_name: &str) -> &PresenterModel {
        self.model.error = None;
        let old_name = self.name_index.get(id).cloned();
        match old_name {
            Some(old_name) => {
                self.model.pending_replace = Some(PendingReplace {
                    id: id.into(),
                    old_name,
                    new_name: new_name.into(),
                });
            }
            None => {
                self.model.error = Some(ErrorView {
                    title: "Cannot stage replace".into(),
                    detail: "profile not found".into(),
                    recovery: None,
                });
            }
        }
        &self.model
    }

    pub fn confirm_replace(&mut self) -> &PresenterModel {
        let Some(pending) = self.model.pending_replace.clone() else {
            return &self.model;
        };
        let id = ProfileId(pending.id);
        match self
            .client
            .replace_profile(self.uid, &id, &pending.new_name)
        {
            Ok(()) => {
                self.model.pending_replace = None;
                self.model.message = Some(format!(
                    "Replaced '{}' with new enrollment as '{}'",
                    pending.old_name, pending.new_name
                ));
                self.refresh();
            }
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    pub fn cancel_replace(&mut self) -> &PresenterModel {
        self.model.pending_replace = None;
        &self.model
    }

    /// USA-3: Confirm a replace triggered by a duplicate-name enrollment
    /// attempt. Deletes the old profile and starts a fresh v3 enrollment
    /// with the same name so the user goes through the normal capture flow.
    pub fn confirm_replace_v3(&mut self) -> &PresenterModel {
        let Some(pending) = self.model.pending_replace.clone() else {
            return &self.model;
        };
        match self
            .client
            .delete_profile(self.uid, &ProfileId(pending.id.clone()))
        {
            Ok(()) => {
                self.model.pending_replace = None;
                self.model.error = None;
                self.name_index.remove(&pending.id);
                self.start_enrollment_v3(&pending.new_name);
            }
            Err(err) => self.set_error(&err),
        }
        &self.model
    }

    pub fn rename_profile(&mut self, id: &str, new_name: &str) -> &PresenterModel {
        self.model.error = None;
        if new_name.trim().is_empty() {
            self.model.error = Some(ErrorView {
                title: "Invalid name".into(),
                detail: "Profile name cannot be empty".into(),
                recovery: None,
            });
            return &self.model;
        }
        if self.name_index.values().any(|n| n == new_name) {
            self.model.error = Some(ErrorView {
                title: "Duplicate name".into(),
                detail: "A profile with this name already exists".into(),
                recovery: None,
            });
            return &self.model;
        }
        match self
            .client
            .rename_profile(self.uid, &ProfileId(id.into()), new_name)
        {
            Ok(()) => {
                self.model.message = Some(format!("Renamed profile to '{new_name}'"));
                self.refresh();
            }
            Err(err) => self.profile_change_failed(&err),
        }
        &self.model
    }

    pub fn enable_profile(&mut self, id: &str, enabled: bool) -> &PresenterModel {
        self.model.error = None;
        match self
            .client
            .enable_profile(self.uid, &ProfileId(id.into()), enabled)
        {
            Ok(()) => {
                self.model.message = Some(format!(
                    "Profile {}",
                    if enabled { "enabled" } else { "disabled" }
                ));
                self.refresh();
            }
            Err(err) => self.profile_change_failed(&err),
        }
        &self.model
    }

    pub fn delete_profile(&mut self, id: &str) -> &PresenterModel {
        self.model.error = None;
        match self.client.delete_profile(self.uid, &ProfileId(id.into())) {
            Ok(()) => {
                self.model.message = Some("Profile deleted".into());
                self.refresh();
            }
            Err(err) => self.profile_change_failed(&err),
        }
        &self.model
    }

    /// v2: Toggle a PAM service. The app must have unlocked the manager.
    ///
    /// This is the raw apply — it bypasses the high-impact confirmation
    /// staging. The view should call [`Self::request_pam_toggle`] instead,
    /// which stages risky enable requests. Tests and `confirm_pam_toggle`
    /// call this directly.
    ///
    /// Unsupported services are refused here as a defence-in-depth guard;
    /// the view greys out their switches, and [`Self::request_pam_toggle`]
    /// also refuses them.
    pub fn set_pam_service_enabled(&mut self, service_id: &str, enabled: bool) -> &PresenterModel {
        self.model.error = None;

        if let Some(svc) = self.model.pam_services.iter().find(|s| s.id == service_id) {
            if svc.compatibility == crate::client::PamServiceCompatibility::Unsupported {
                self.model.error = Some(ErrorView {
                    title: "Unsupported PAM service".into(),
                    detail: format!(
                        "'{}' cannot be enabled — its PAM stack shape is incompatible.",
                        svc.display_name
                    ),
                    recovery: None,
                });
                return &self.model;
            }
        }

        match self.client.set_pam_service_enabled(service_id, enabled) {
            Ok(success) => {
                if success {
                    self.model.message = Some(format!(
                        "PAM service '{service_id}' {}",
                        if enabled { "enabled" } else { "disabled" }
                    ));
                } else {
                    self.model.error = Some(ErrorView {
                        title: "PAM toggle failed".into(),
                        detail: format!(
                            "Daemon refused to {state} '{service_id}'",
                            state = if enabled { "enable" } else { "disable" }
                        ),
                        recovery: None,
                    });
                }
                self.refresh();
            }
            Err(err) => {
                self.set_error(&err);
                // Re-read the service list so the switch snaps back to what is
                // actually configured. `refresh_pam_services`, not `refresh`:
                // the latter opens with `self.model.error = None` and would
                // erase the error we just recorded. Not from a daemon that is
                // gone: the list there is stays, and the switch goes back to
                // it.
                if !daemon_is_gone(&err) {
                    self.refresh_pam_services();
                }
            }
        }
        &self.model
    }

    /// v2: Request a PAM service toggle. This is the entry point the view
    /// calls when the user flips a switch.
    ///
    /// - Disabling any service applies immediately.
    /// - Enabling a `Safe` service applies immediately.
    /// - Enabling an `Unsupported` service is refused with an error.
    /// - Enabling a `Risky` (high-impact) service stages a
    ///   [`PendingPamToggle`] in the model. The view shows the experimental-
    ///   risk confirmation dialog; the user must acknowledge before
    ///   [`Self::confirm_pam_toggle`] applies the toggle.
    pub fn request_pam_toggle(&mut self, service_id: &str, enabled: bool) -> &PresenterModel {
        self.model.error = None;
        self.model.pending_pam_toggle = None;

        let Some(svc) = self
            .model
            .pam_services
            .iter()
            .find(|s| s.id == service_id)
            .cloned()
        else {
            self.model.error = Some(ErrorView {
                title: "PAM service not found".into(),
                detail: format!("Unknown PAM service '{service_id}'"),
                recovery: None,
            });
            return &self.model;
        };

        if svc.compatibility == crate::client::PamServiceCompatibility::Unsupported {
            self.model.error = Some(ErrorView {
                title: "Unsupported PAM service".into(),
                detail: format!(
                    "'{}' cannot be enabled — its PAM stack shape is incompatible.",
                    svc.display_name
                ),
                recovery: None,
            });
            return &self.model;
        }

        if !enabled {
            return self.set_pam_service_enabled(service_id, false);
        }

        if svc.compatibility == crate::client::PamServiceCompatibility::Risky {
            self.model.pending_pam_toggle = Some(PendingPamToggle {
                id: svc.id.clone(),
                display_name: svc.display_name.clone(),
                enabled: true,
                high_impact: true,
            });
            return &self.model;
        }

        self.set_pam_service_enabled(service_id, true)
    }

    /// v2: Apply the staged high-impact PAM toggle after the user confirms.
    pub fn confirm_pam_toggle(&mut self) -> &PresenterModel {
        let Some(pending) = self.model.pending_pam_toggle.clone() else {
            return &self.model;
        };
        self.model.pending_pam_toggle = None;
        self.set_pam_service_enabled(&pending.id, pending.enabled)
    }

    /// v2: Cancel the staged high-impact PAM toggle. The switch reverts to
    /// its previous (disabled) state on the next render.
    pub fn cancel_pam_toggle(&mut self) -> &PresenterModel {
        self.model.pending_pam_toggle = None;
        &self.model
    }

    /// Override what the local camera probe reported.
    ///
    /// The probe reads the real `/sys` and the real quirks directory, so a
    /// test cannot arrange three of its four outcomes by any other means —
    /// which is why the System page's camera row went for so long with two
    /// subtitles covering three conditions.
    ///
    /// **This is for tests only** — not part of the production API.
    pub fn set_camera_presence_for_test(&mut self, presence: crate::CameraPresence) {
        if let Some(system) = self.model.system.as_mut() {
            system.camera = presence;
        }
    }

    pub fn dismiss_error(&mut self) -> &PresenterModel {
        self.model.error = None;
        &self.model
    }

    fn set_error(&mut self, err: &ManagerError) {
        if matches!(err, ManagerError::Challenge(_)) {
            self.locked_out();
        }
        let recovery = RecoveryHint::for_error(err);
        let title = match err {
            ManagerError::DaemonUnavailable(_) => "Daemon unavailable".into(),
            ManagerError::ServiceNotRegistered => "Service not registered".into(),
            ManagerError::Denied(_) => "Authentication denied".into(),
            ManagerError::Challenge(_) => "Authentication required".into(),
            ManagerError::UnlockUnavailable(_) => "Authentication unavailable".into(),
            ManagerError::NotFound(_) => "Not found".into(),
            ManagerError::Exists(_) => "Already exists".into(),
            ManagerError::SessionNotFound(_) => "Session not found".into(),
            ManagerError::SessionBusy(_) => "Session busy".into(),
            ManagerError::State(_) => "Operation failed".into(),
            // Same wording as the PAM surface (§8.3 `FailureReason::CameraBusy`)
            // so the phrase a user learns at the lock screen is the phrase
            // they meet in Settings.
            ManagerError::CameraBusy(_) => "Camera is busy".into(),
            ManagerError::IncompatibleVersion(_) => "Version mismatch".into(),
            ManagerError::Unsupported(_) => "Unsupported".into(),
            ManagerError::Rollback(_) => "Rollback".into(),
            ManagerError::Conflict(_) => "Conflict".into(),
            ManagerError::Transport(_) => "Connection error".into(),
        };
        let detail = match err {
            // The generic detail is the error's own Display, which for a busy
            // camera restates the title and then names an ioctl:
            // "camera is busy: in use by another program (V4L2 VIDIOC_S_FMT
            // returned EBUSY)". Under a row already titled "Camera is busy"
            // that is a repetition and a tensor of jargon. The ioctl stays in
            // the recovery hint's "Technical detail" line, where a reader who
            // wants it can find it.
            ManagerError::CameraBusy(_) => "Another program has the camera open.".to_string(),
            other => other.to_string(),
        };
        self.model.error = Some(ErrorView {
            title,
            detail,
            recovery,
        });
    }
}

impl<C: ManagerClient + Send + Sync + 'static> ProfilePresenter<C> {
    /// Dispatch a blocking action on the glib thread pool so the GTK main
    /// loop never blocks on a D-Bus round-trip. The `action` closure runs
    /// on a worker thread; it receives a cloned `Arc<C>` and should send
    /// its result back to the main thread via a `glib::MainContext::channel`
    /// set up by the view. The join handle is stored in `pending_task` for
    /// cancellation via [`Self::cancel_pending`].
    ///
    /// **Note:** This method requires a running `glib::MainContext` (i.e.
    /// the GTK application is active). It is not used in unit tests, which
    /// call the synchronous methods directly.
    pub fn dispatch_async<F>(&mut self, action: F)
    where
        F: FnOnce(Arc<C>) + Send + 'static,
    {
        // Abort any previous in-flight task before starting a new one.
        self.cancel_pending();
        let client = Arc::clone(&self.client);
        self.model.is_loading = true;
        let handle = glib::spawn_future(async move {
            action(client);
        });
        self.pending_task = Some(handle);
    }

    /// Mark the async task as complete and clear the loading flag. Called
    /// from the view's idle callback after the background result has been
    /// applied to the model.
    pub fn mark_async_complete(&mut self) {
        self.pending_task = None;
        self.model.is_loading = false;
    }
}

/// Whether an error says that the daemon is not there to be asked: it did
/// not answer, went away, or was never started. An answer from the daemon,
/// however unwelcome, is not that.
///
/// What follows such an error must not be another question to the same
/// daemon: since the connection gives up on a call after
/// [`namtor_client::dbus_client::METHOD_TIMEOUT`], each one costs that long
/// again.
fn daemon_is_gone(err: &ManagerError) -> bool {
    matches!(
        err,
        ManagerError::DaemonUnavailable(_) | ManagerError::ServiceNotRegistered
    )
}

/// Convenience: run a presenter action and return the resulting model clone.
/// Used by tests to snapshot state without borrowing the presenter.
pub fn after<C: ManagerClient + Sized>(
    presenter: &mut ProfilePresenter<C>,
    action: impl FnOnce(&mut ProfilePresenter<C>),
) -> PresenterModel {
    action(presenter);
    presenter.model().clone()
}
