// SPDX-License-Identifier: GPL-3.0-only
//! Settings shell for the Nam-tor settings app.
//!
//! The shell owns a top-level [`adw::ApplicationWindow`] whose content *is*
//! the user interface — the standalone settings-app shape:
//!
//! ```text
//! AdwApplicationWindow
//! └── AdwNavigationView                (enrollment / review sub-pages)
//!     └── AdwNavigationPage "Nam-tor"
//!         └── AdwToolbarView
//!             ├── top:    AdwHeaderBar (title widget: AdwViewSwitcher)
//!             ├── content:AdwViewStack (Profiles / Authentication / System)
//!             └── bottom: AdwViewSwitcherBar (revealed on narrow layouts)
//! ```
//!
//! An earlier revision hosted an [`adw::PreferencesDialog`] inside an empty,
//! never-presented window. A libadwaita 1.5 `AdwDialog` renders *inside* its
//! parent window, so an unmapped, contentless host displayed nothing at all.
//! The window is now the UI and [`Shell::present`] presents it.
//!
//! The enrollment flow pushes capture and review sub-pages onto the
//! [`adw::NavigationView`] via [`Shell::push_subpage`] / [`Shell::pop_subpage`].
//! Sub-pages MUST be wrapped in [`adw::NavigationPage`] (that is what
//! `AdwNavigationView` accepts).
//!
//! Note: the Rust `libadwaita` crate drops the `Adw` prefix — the types are
//! `adw::ViewStack`, `adw::PreferencesPage`, etc. The `v1_5` feature is
//! enabled in `crates/namtor-ui/Cargo.toml`.

use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::{
    ActionRowExt, AdwApplicationWindowExt, PreferencesGroupExt, PreferencesPageExt,
};

use crate::{tr, tr_args};

/// Width, in scalable pixels, below which the header-bar view switcher is
/// replaced by a bottom [`adw::ViewSwitcherBar`].
const NARROW_BREAKPOINT_SP: f64 = 550.0;

/// Destination identifiers for the settings shell. Each destination maps to
/// one [`adw::PreferencesPage`] in the window's [`adw::ViewStack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Destination {
    #[default]
    Profiles,
    Authentication,
    System,
}

impl Destination {
    /// Human-readable title for the destination (used as the page title).
    pub fn title(&self) -> &'static str {
        match self {
            Self::Profiles => "Profiles",
            Self::Authentication => "Authentication",
            Self::System => "System",
        }
    }

    /// Icon name for the destination (shown in the view switcher).
    ///
    /// Every name here MUST exist in the Adwaita icon theme, otherwise the
    /// switcher renders a broken-image placeholder. `authenticator-symbolic`
    /// (used before) does not exist; `dialog-password-symbolic` does.
    pub fn icon_name(&self) -> &'static str {
        match self {
            Self::Profiles => "system-users-symbolic",
            Self::Authentication => "dialog-password-symbolic",
            Self::System => "emblem-system-symbolic",
        }
    }

    /// Name for the view-stack page (used as the page name for navigation).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Profiles => "profiles",
            Self::Authentication => "authentication",
            Self::System => "system",
        }
    }

    /// Inverse of [`Destination::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::all().find(|d| d.name() == name)
    }

    /// Iterate over all destinations in order.
    pub fn all() -> impl Iterator<Item = Self> {
        [Self::Profiles, Self::Authentication, Self::System].into_iter()
    }
}

/// Settings shell: an [`adw::ApplicationWindow`] whose content is an
/// [`adw::ViewStack`] with three destinations, plus an
/// [`adw::NavigationView`] for the enrollment sub-pages.
pub struct Shell {
    pub window: adw::ApplicationWindow,
    pub view_stack: adw::ViewStack,
    pub profiles_page: adw::PreferencesPage,
    pub auth_page: adw::PreferencesPage,
    pub system_page: adw::PreferencesPage,
    /// Navigation host for the enrollment / review sub-pages. Its root page
    /// is the settings window content itself.
    navigation_view: adw::NavigationView,
    /// Groups currently added to the profiles page. Tracked so a re-render
    /// can remove the previous set before adding the new one.
    profiles_groups: Vec<adw::PreferencesGroup>,
    auth_groups: Vec<adw::PreferencesGroup>,
    system_groups: Vec<adw::PreferencesGroup>,
    current_destination: Destination,
}

/// What a page says when it stands in for the whole app: the daemon is being
/// contacted, it cannot be reached, or it can and this window has not
/// unlocked it.
struct Gate {
    title: String,
    explanation: String,
    /// The row's heading, and the accessible name of the group.
    status: String,
    /// The row's second line.
    detail: String,
    /// The icon in front of the row. `None` is a spinner: nothing is wrong,
    /// something is under way.
    icon: Option<&'static str>,
    /// What to do about it, one numbered row each.
    steps: Vec<String>,
    /// The page's one button. `None` while something is under way: there is
    /// nothing to press until it has ended.
    action: Option<GateAction>,
}

struct GateAction {
    /// Button label, with a mnemonic.
    label: String,
    /// Accessible name of the button.
    name: String,
    hint: String,
}

impl GateAction {
    fn retry() -> Self {
        Self {
            label: tr("_Retry"),
            name: tr("Retry connection"),
            hint: tr("Try reconnecting to the Nam-tor daemon"),
        }
    }

    fn unlock() -> Self {
        Self {
            label: tr("_Unlock"),
            name: tr("Unlock"),
            hint: tr("Authenticate as an administrator"),
        }
    }

    fn ask_again() -> Self {
        Self {
            label: tr("_Try Again"),
            name: tr("Try unlocking again"),
            hint: tr("Ask for the administrator password again"),
        }
    }
}

/// Why these settings are locked at all. Said on every page that is about
/// the unlock.
fn why_locked() -> String {
    tr(
        "Face authentication is managed by an administrator. Unlock once and this \
         window stays unlocked until you close it.",
    )
}

/// The way round a password dialog that cannot be shown.
fn sudo_step() -> String {
    tr("From a terminal, sudo works without unlocking: sudo namtor-cli …")
}

impl Gate {
    fn connecting() -> Self {
        Self {
            title: tr("Connecting…"),
            explanation: tr("The settings are contacting the Nam-tor daemon."),
            status: tr("Connecting to the Nam-tor daemon"),
            detail: tr("It is started now if it was not running."),
            icon: None,
            steps: Vec::new(),
            action: None,
        }
    }

    fn authenticating() -> Self {
        Self {
            title: tr("Waiting for authentication…"),
            explanation: why_locked(),
            status: tr("Waiting for the password dialog"),
            detail: tr(
                "Enter an administrator password in the dialog that has opened. It may be \
                 behind this window.",
            ),
            icon: None,
            steps: Vec::new(),
            action: None,
        }
    }

    fn offline(error_detail: &str) -> Self {
        let explanation = tr("The settings app cannot communicate with the system daemon.");
        Self {
            title: tr("Cannot reach the Nam-tor daemon"),
            status: tr("Nam-tor daemon unreachable"),
            detail: if error_detail.is_empty() {
                explanation.clone()
            } else {
                tr(error_detail)
            },
            explanation,
            icon: Some("dialog-warning-symbolic"),
            steps: Vec::new(),
            action: Some(GateAction::retry()),
        }
    }

    fn locked() -> Self {
        Self {
            title: tr("Locked"),
            explanation: why_locked(),
            status: tr("Administrator authentication required"),
            detail: tr("Nothing was changed. Unlock to enter an administrator password."),
            icon: Some("changes-prevent-symbolic"),
            steps: Vec::new(),
            action: Some(GateAction::unlock()),
        }
    }

    /// Unlocked once, and not any more: the daemon was restarted underneath
    /// this window and has forgotten it.
    fn locked_again() -> Self {
        Self {
            status: tr("This window is locked again"),
            detail: tr(
                "The Nam-tor daemon was restarted and no longer knows this window. Nothing \
                 was changed. Unlock again, then repeat what you were doing.",
            ),
            ..Self::locked()
        }
    }

    /// Nobody could be asked for the password. `reason` is the daemon's own
    /// account, one of a few fixed sentences; each has its own words here
    /// and its own first thing to do. A sentence this build does not know is
    /// shown as it came.
    fn unlock_unavailable(reason: &str) -> Self {
        let agent_step = || {
            tr(
                "A polkit authentication agent has to be running in your session. Most \
                 desktops start one; a session without a desktop may not.",
            )
        };
        let (status, first_step) = match reason {
            "no authentication agent is running in this session" => (
                tr("No authentication agent is running in this session"),
                agent_step(),
            ),
            "polkit could not be asked" => (
                tr("The authorization service (polkit) could not be asked"),
                tr("Check that polkit is installed and running: systemctl status polkit"),
            ),
            "the password dialog was not answered in time" => (
                tr("The password dialog was not answered in time"),
                tr("Try again and answer the password dialog. It may open behind this window."),
            ),
            other => (
                tr_args("The Nam-tor daemon said: {}", &[other]),
                agent_step(),
            ),
        };
        Self {
            title: tr("No password dialog could be shown"),
            explanation: tr(
                "These settings stay locked until an administrator has authenticated, and \
                 nothing could ask for the password.",
            ),
            status,
            detail: tr("Nothing was changed."),
            icon: Some("dialog-warning-symbolic"),
            steps: vec![first_step, sudo_step()],
            action: Some(GateAction::ask_again()),
        }
    }

    /// The daemon refused to ask because a request is waiting already: this
    /// connection's own, or as many as the daemon lets wait at once.
    fn unlock_waiting(detail: &str) -> Self {
        Self {
            title: tr("Locked"),
            explanation: why_locked(),
            status: tr("A password request is already waiting"),
            detail: tr(
                "A password dialog for Nam-tor has not been answered yet. Find it and \
                 answer or close it, then try again.",
            ),
            icon: Some("changes-prevent-symbolic"),
            steps: vec![tr_args("Technical detail: {}", &[detail])],
            action: Some(GateAction::ask_again()),
        }
    }

    /// The daemon that answered is not the one these settings were built
    /// for: it runs on from before an update.
    fn version_mismatch(detail: &str) -> Self {
        Self {
            title: tr("Settings and the daemon are different versions"),
            explanation: tr("The Nam-tor daemon that is running does not match these settings."),
            status: tr("The daemon has to be restarted"),
            detail: tr("The namtor packages were updated without restarting the daemon."),
            icon: Some("dialog-warning-symbolic"),
            steps: vec![
                tr("Restart it: sudo systemctl restart namtor-daemon"),
                tr(
                    "If that does not help, the two packages are from different releases: \
                     reinstall namtor and namtor-ui together",
                ),
                tr_args("Technical detail: {}", &[detail]),
            ],
            action: Some(GateAction::retry()),
        }
    }
}

impl Shell {
    /// Construct the settings shell: an `ApplicationWindow` whose content is
    /// a `ToolbarView` with a `HeaderBar` + `ViewSwitcher` over a `ViewStack`
    /// holding the three `PreferencesPage` destinations.
    pub fn new(app: &adw::Application) -> Self {
        let profiles_page = Self::build_page(Destination::Profiles, "Profiles settings page");
        let auth_page =
            Self::build_page(Destination::Authentication, "Authentication settings page");
        let system_page = Self::build_page(Destination::System, "System settings page");

        // The three destinations as real pages of a view stack.
        let view_stack = adw::ViewStack::new();
        for (dest, page) in [
            (Destination::Profiles, &profiles_page),
            (Destination::Authentication, &auth_page),
            (Destination::System, &system_page),
        ] {
            view_stack.add_titled_with_icon(
                page,
                Some(dest.name()),
                &tr(dest.title()),
                dest.icon_name(),
            );
        }

        let switcher = adw::ViewSwitcher::builder()
            .stack(&view_stack)
            .policy(adw::ViewSwitcherPolicy::Wide)
            .build();

        let header = adw::HeaderBar::builder().title_widget(&switcher).build();

        let switcher_bar = adw::ViewSwitcherBar::builder().stack(&view_stack).build();

        let toolbar = adw::ToolbarView::builder().content(&view_stack).build();
        toolbar.add_top_bar(&header);
        toolbar.add_bottom_bar(&switcher_bar);

        // Enrollment and review are pushed on top of the settings root.
        let root_page = adw::NavigationPage::builder()
            .title(tr("Nam-tor"))
            .tag("settings")
            .child(&toolbar)
            .build();
        let navigation_view = adw::NavigationView::new();
        navigation_view.add(&root_page);

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(tr("Nam-tor"))
            .default_width(800)
            .default_height(620)
            .width_request(360)
            .height_request(294)
            .build();
        window.update_property(&[gtk4::accessible::Property::Label(&tr("Nam-tor settings"))]);
        window.set_content(Some(&navigation_view));

        // Narrow layouts move the switcher from the header bar to a bottom
        // bar, which is what keeps the window usable at phone width.
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            NARROW_BREAKPOINT_SP,
            adw::LengthUnit::Sp,
        ));
        // A GValue holding a NULL widget clears the header-bar title widget;
        // passing `None` outright trips `adw_breakpoint_add_setter`'s
        // `G_IS_VALUE (value)` assertion.
        let no_title_widget = glib::Value::from_type(gtk4::Widget::static_type());
        breakpoint.add_setter(&header, "title-widget", Some(&no_title_widget));
        breakpoint.add_setter(&switcher_bar, "reveal", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);

        Self {
            window,
            view_stack,
            profiles_page,
            auth_page,
            system_page,
            navigation_view,
            profiles_groups: Vec::new(),
            auth_groups: Vec::new(),
            system_groups: Vec::new(),
            current_destination: Destination::Profiles,
        }
    }

    fn build_page(destination: Destination, accessible_label: &str) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::builder()
            .title(tr(destination.title()))
            .icon_name(destination.icon_name())
            .name(destination.name())
            .build();
        page.update_property(&[gtk4::accessible::Property::Label(&tr(accessible_label))]);
        page
    }

    /// Get the current active destination. Reads the live view stack so a
    /// switcher click is reflected, falling back to the last destination
    /// set programmatically.
    pub fn active_destination(&self) -> Destination {
        self.view_stack
            .visible_child_name()
            .and_then(|name| Destination::from_name(name.as_str()))
            .unwrap_or(self.current_destination)
    }

    /// Switch to a different destination by setting the view stack's visible
    /// page to the matching `PreferencesPage`.
    pub fn set_destination(&mut self, destination: Destination) {
        self.current_destination = destination;
        self.view_stack.set_visible_child_name(destination.name());
    }

    /// Get the `PreferencesPage` for the Profiles destination.
    pub fn profiles_page(&self) -> &adw::PreferencesPage {
        &self.profiles_page
    }

    /// Get the `PreferencesPage` for the Authentication destination.
    pub fn auth_page(&self) -> &adw::PreferencesPage {
        &self.auth_page
    }

    /// Get the `PreferencesPage` for the System destination.
    pub fn system_page(&self) -> &adw::PreferencesPage {
        &self.system_page
    }

    /// Replace the Profiles page content with a single `PreferencesGroup`,
    /// removing any previously added groups.
    pub fn set_profiles_content(&mut self, group: &adw::PreferencesGroup) {
        self.clear_profiles();
        self.profiles_page.add(group);
        self.profiles_groups.push(group.clone());
    }

    /// Replace the Authentication page content with a single
    /// `PreferencesGroup`, removing any previously added groups.
    pub fn set_auth_content(&mut self, group: &adw::PreferencesGroup) {
        self.clear_auth();
        self.auth_page.add(group);
        self.auth_groups.push(group.clone());
    }

    /// Replace the System page content with a single `PreferencesGroup`,
    /// removing any previously added groups.
    pub fn set_system_content(&mut self, group: &adw::PreferencesGroup) {
        self.clear_system();
        self.system_page.add(group);
        self.system_groups.push(group.clone());
    }

    /// Add a `PreferencesGroup` to the Profiles page without clearing
    /// existing groups. Used by renderers that build multiple titled
    /// groups for one destination.
    pub fn add_profiles_group(&mut self, group: &adw::PreferencesGroup) {
        self.profiles_page.add(group);
        self.profiles_groups.push(group.clone());
    }

    /// Add a `PreferencesGroup` to the Authentication page without clearing.
    pub fn add_auth_group(&mut self, group: &adw::PreferencesGroup) {
        self.auth_page.add(group);
        self.auth_groups.push(group.clone());
    }

    /// Add a `PreferencesGroup` to the System page without clearing.
    pub fn add_system_group(&mut self, group: &adw::PreferencesGroup) {
        self.system_page.add(group);
        self.system_groups.push(group.clone());
    }

    /// Remove all tracked groups from the Profiles page.
    pub fn clear_profiles(&mut self) {
        for g in self.profiles_groups.drain(..) {
            self.profiles_page.remove(&g);
        }
    }

    /// Remove all tracked groups from the Authentication page.
    pub fn clear_auth(&mut self) {
        for g in self.auth_groups.drain(..) {
            self.auth_page.remove(&g);
        }
    }

    /// Remove all tracked groups from the System page.
    pub fn clear_system(&mut self) {
        for g in self.system_groups.drain(..) {
            self.system_page.remove(&g);
        }
    }

    /// Push an enrollment sub-page onto the window's navigation stack.
    /// The sub-page MUST be wrapped in an `adw::NavigationPage`.
    pub fn push_subpage(&self, page: &adw::NavigationPage) {
        self.navigation_view.push(page);
    }

    /// Pop the current sub-page from the window's navigation stack.
    /// Returns `true` if a sub-page was popped (the settings root never
    /// pops).
    pub fn pop_subpage(&self) -> bool {
        self.navigation_view.pop()
    }

    /// Show a loading status page in the current destination. Renders a
    /// `PreferencesGroup` with a single informational row so the user sees
    /// a loading state within the preferences idiom.
    pub fn show_loading(&mut self) {
        let group = adw::PreferencesGroup::builder()
            .title(tr("Loading…"))
            .build();
        let row = adw::ActionRow::builder()
            .title(tr("Loading Nam-tor settings"))
            .subtitle(tr("Please wait while the daemon is contacted."))
            .build();
        row.update_property(&[gtk4::accessible::Property::Label(&tr(
            "Loading Nam-tor settings",
        ))]);
        group.add(&row);

        match self.active_destination() {
            Destination::Profiles => self.set_profiles_content(&group),
            Destination::Authentication => self.set_auth_content(&group),
            Destination::System => self.set_system_content(&group),
        }
    }

    /// Show an offline/error status page with a retry action on **every**
    /// destination — an unreachable daemon makes all three tabs useless, and
    /// leaving the other two blank looks broken.
    ///
    /// The retry action is a real `suggested-action` pill button below the
    /// group, not a list row, so it reads as the primary action.
    pub fn show_offline(&mut self, error_detail: &str, on_retry: impl Fn() + 'static) {
        self.show_gate(&Gate::offline(error_detail), on_retry);
    }

    /// Replace every page with "Connecting…": the daemon is being contacted,
    /// and started if it was not running. There is nothing to press.
    pub fn show_connecting(&mut self) {
        self.show_gate(&Gate::connecting(), || {});
    }

    /// Replace every page with "Waiting for authentication…": the daemon has
    /// asked for an administrator, and the desktop's password dialog is up.
    pub fn show_authenticating(&mut self) {
        self.show_gate(&Gate::authenticating(), || {});
    }

    /// Replace every page with the locked state: the daemon is there, and the
    /// user has not authenticated as an administrator. `on_unlock` asks
    /// again.
    pub fn show_locked(&mut self, on_unlock: impl Fn() + 'static) {
        self.show_gate(&Gate::locked(), on_unlock);
    }

    /// The locked state of a window that had unlocked: the daemon was
    /// restarted and has forgotten it. `on_unlock` asks again.
    pub fn show_locked_again(&mut self, on_unlock: impl Fn() + 'static) {
        self.show_gate(&Gate::locked_again(), on_unlock);
    }

    /// Replace every page with what to do when nobody could be asked for the
    /// password. `reason` is the daemon's account of why. `on_retry` asks
    /// again.
    pub fn show_unlock_unavailable(&mut self, reason: &str, on_retry: impl Fn() + 'static) {
        self.show_gate(&Gate::unlock_unavailable(reason), on_retry);
    }

    /// Replace every page with the state of an unlock the daemon would not
    /// start because one is waiting for its dialog already. `on_retry` asks
    /// again.
    pub fn show_unlock_waiting(&mut self, detail: &str, on_retry: impl Fn() + 'static) {
        self.show_gate(&Gate::unlock_waiting(detail), on_retry);
    }

    /// Replace every page with the explanation of a daemon that is not the
    /// version these settings were built for. `on_retry` connects again.
    pub fn show_version_mismatch(&mut self, detail: &str, on_retry: impl Fn() + 'static) {
        self.show_gate(&Gate::version_mismatch(detail), on_retry);
    }

    /// Take the window's controls away while the daemon is being waited for,
    /// or give them back. The window itself stays alive: it repaints, moves
    /// and closes.
    pub fn set_busy(&self, busy: bool) {
        self.navigation_view.set_sensitive(!busy);
        self.window
            .set_cursor_from_name(if busy { Some("progress") } else { None });
    }

    /// Whether [`Self::set_busy`] has taken the controls away.
    pub fn is_busy(&self) -> bool {
        !self.navigation_view.is_sensitive()
    }

    fn show_gate(&mut self, gate: &Gate, on_action: impl Fn() + 'static) {
        let on_action: Rc<dyn Fn()> = Rc::new(on_action);
        let profiles = Self::build_gate_group(gate, Rc::clone(&on_action));
        let auth = Self::build_gate_group(gate, Rc::clone(&on_action));
        let system = Self::build_gate_group(gate, on_action);
        self.set_profiles_content(&profiles);
        self.set_auth_content(&auth);
        self.set_system_content(&system);
    }

    fn build_gate_group(gate: &Gate, on_action: Rc<dyn Fn()>) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title(&gate.title)
            .description(&gate.explanation)
            // The group is the only content on the page, so centre it
            // rather than leaving it stranded against the top edge.
            .vexpand(true)
            .valign(gtk4::Align::Center)
            .build();
        group.update_property(&[gtk4::accessible::Property::Label(&gate.status)]);

        // Plain text throughout: the status and the steps can carry what the
        // daemon or the bus said, and a row whose text does not parse as
        // markup shows nothing at all.
        let status_row = adw::ActionRow::builder()
            .title(&gate.status)
            .subtitle(&gate.detail)
            .subtitle_lines(0)
            .use_markup(false)
            .build();
        match gate.icon {
            Some(name) => {
                let icon = gtk4::Image::from_icon_name(name);
                icon.add_css_class("warning");
                status_row.add_prefix(&icon);
            }
            None => {
                let spinner = gtk4::Spinner::builder()
                    .spinning(true)
                    .valign(gtk4::Align::Center)
                    .build();
                status_row.add_prefix(&spinner);
                // Something under way is told to a screen reader when it
                // starts, as the result row of the recognition test is.
                status_row.set_accessible_role(gtk4::AccessibleRole::Status);
            }
        }
        status_row.update_property(&[
            gtk4::accessible::Property::Label(&gate.status),
            gtk4::accessible::Property::Description(&gate.explanation),
        ]);
        group.add(&status_row);

        for (i, step) in gate.steps.iter().enumerate() {
            let row = adw::ActionRow::builder()
                .title(tr_args("{}. {}", &[&(i + 1).to_string(), step]))
                .title_lines(0)
                .use_markup(false)
                .build();
            row.add_css_class("property");
            group.add(&row);
        }

        if let Some(action) = &gate.action {
            let button = gtk4::Button::builder()
                .label(&action.label)
                .use_underline(true)
                .halign(gtk4::Align::Center)
                .margin_top(18)
                .tooltip_text(&action.hint)
                .css_classes(["suggested-action", "pill"])
                .build();
            button.update_property(&[
                gtk4::accessible::Property::Label(&action.name),
                gtk4::accessible::Property::Description(&action.hint),
            ]);
            button.connect_clicked(move |_| {
                on_action();
            });
            group.add(&button);
        }

        group
    }

    /// Present the settings window on screen.
    pub fn present(&self) {
        self.window.present();
    }

    /// Get a reference to the settings window.
    pub fn window(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    /// Get a reference to the view stack holding the three destinations.
    pub fn view_stack(&self) -> &adw::ViewStack {
        &self.view_stack
    }

    /// Get a reference to the navigation view hosting the enrollment and
    /// review sub-pages.
    pub fn navigation_view(&self) -> &adw::NavigationView {
        &self.navigation_view
    }
}
