// SPDX-License-Identifier: GPL-3.0-only
//! Shared helpers for the integration tests.

#![allow(dead_code)]

use std::sync::mpsc::channel;
use std::sync::{Mutex, OnceLock};

use namtor_ui::presenter::ProfilePresenter;
use namtor_ui::ManagerClient;

// ---------------------------------------------------------------------------
// GTK test thread: a dedicated thread that initializes GTK and runs all
// GTK/libadwaita operations. The Rust test runner creates a new thread per
// test even with --test-threads=1, but GTK and libadwaita require all
// operations on the thread that called gtk4::init(). This helper spawns a
// single thread, initializes GTK on it, and dispatches test closures to it.
// ---------------------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send + 'static>;

static GTK_THREAD: OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> = OnceLock::new();

fn gtk_thread_sender() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    GTK_THREAD.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::Builder::new()
            .name("gtk-test-thread".into())
            .spawn(move || {
                gtk4::init().expect("gtk4::init() failed in gtk-test-thread");
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("failed to spawn gtk test thread");
        Mutex::new(tx)
    })
}

/// Run a closure on the dedicated GTK thread. The closure must be `Send`
/// (it can only capture `Send` data), but it can create and use GTK/libadwaita
/// widgets freely inside. Panics are propagated to the calling test thread.
pub fn run_gtk_test<F: FnOnce() + Send + 'static>(f: F) {
    let (tx, rx) = channel();
    gtk_thread_sender()
        .lock()
        .unwrap()
        .send(Box::new(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = tx.send(result);
        }))
        .expect("gtk test thread channel closed");
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("gtk test thread died unexpectedly"),
    }
}

/// Recursively collect all user-visible text from a widget tree.
/// Returns labels, action-row titles/subtitles, button labels, and
/// preferences-group/page titles. Useful for asserting that rendered
/// content contains expected strings without scanning source code.
pub fn collect_widget_text(widget: &gtk4::Widget) -> Vec<String> {
    let mut texts = Vec::new();
    collect_text_recursive(widget, &mut texts);
    texts
}

fn collect_text_recursive(widget: &gtk4::Widget, texts: &mut Vec<String>) {
    use gtk4::prelude::*;
    use libadwaita::prelude::*;

    // gtk4::Label
    if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
        texts.push(label.text().to_string());
    }
    // gtk4::Button
    if let Some(btn) = widget.downcast_ref::<gtk4::Button>() {
        if let Some(label) = btn.label() {
            texts.push(label.to_string());
        }
    }
    // Tooltip text (for icon-only buttons that set tooltip_text)
    if let Some(tooltip) = widget.tooltip_text() {
        texts.push(tooltip.to_string());
    }
    // adw::PreferencesRow (base of ActionRow, SwitchRow, EntryRow, etc.)
    if let Some(row) = widget.downcast_ref::<libadwaita::PreferencesRow>() {
        let title = row.title();
        if !title.is_empty() {
            texts.push(title.to_string());
        }
    }
    // adw::ActionRow subtitle
    if let Some(row) = widget.downcast_ref::<libadwaita::ActionRow>() {
        if let Some(subtitle) = row.subtitle() {
            if !subtitle.is_empty() {
                texts.push(subtitle.to_string());
            }
        }
    }
    // adw::PreferencesGroup title and description
    if let Some(group) = widget.downcast_ref::<libadwaita::PreferencesGroup>() {
        let title = group.title();
        if !title.is_empty() {
            texts.push(title.to_string());
        }
        if let Some(desc) = group.description() {
            if !desc.is_empty() {
                texts.push(desc.to_string());
            }
        }
    }
    // adw::PreferencesPage title
    if let Some(page) = widget.downcast_ref::<libadwaita::PreferencesPage>() {
        let title = page.title();
        if !title.is_empty() {
            texts.push(title.to_string());
        }
    }

    // Recurse into children
    let mut child = widget.first_child();
    while let Some(c) = child {
        collect_text_recursive(&c, texts);
        child = c.next_sibling();
    }
}

/// Check if any widget in the tree has a GType name containing `type_name`.
/// Used for negative assertions (e.g. "no ScrolledWindow in the Shell").
pub fn widget_tree_contains_type(widget: &gtk4::Widget, type_name: &str) -> bool {
    use gtk4::prelude::*;
    fn check(widget: &gtk4::Widget, type_name: &str) -> bool {
        if widget.type_().name().contains(type_name) {
            return true;
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if check(&c, type_name) {
                return true;
            }
            child = c.next_sibling();
        }
        false
    }
    check(widget, type_name)
}

/// Visit every `gtk4::Button` in a widget tree. Used by the accessibility
/// tests to assert mnemonics and accessible names on real widgets rather
/// than on a hand-maintained registry.
pub fn for_each_button(widget: &gtk4::Widget, f: &mut dyn FnMut(&gtk4::Button)) {
    use gtk4::prelude::*;
    if let Some(btn) = widget.downcast_ref::<gtk4::Button>() {
        f(btn);
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        for_each_button(&c, f);
        child = c.next_sibling();
    }
}

/// Run a presenter action and return the resulting model clone, so tests can
/// snapshot state without borrowing the presenter.
pub fn after<C: ManagerClient>(
    presenter: &mut ProfilePresenter<C>,
    action: impl FnOnce(&mut ProfilePresenter<C>),
) -> namtor_ui::PresenterModel {
    action(presenter);
    presenter.model().clone()
}

/// Count widgets of a given concrete type in a tree.
///
/// Lets a test assert a control actually exists, not merely that a label
/// mentioning it does — the difference between "the row says Restart Daemon"
/// and "the row can do anything".
pub fn count_widgets_of_type<T: gtk4::glib::object::IsA<gtk4::Widget>>(
    widget: &gtk4::Widget,
) -> usize {
    use gtk4::prelude::*;
    let mut n = 0;
    if widget.downcast_ref::<T>().is_some() {
        n += 1;
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        n += count_widgets_of_type::<T>(&c);
        child = c.next_sibling();
    }
    n
}

/// True if any widget in the tree carries `role`.
pub fn has_accessible_role(widget: &gtk4::Widget, role: gtk4::AccessibleRole) -> bool {
    use gtk4::prelude::*;
    if widget.accessible_role() == role {
        return true;
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if has_accessible_role(&c, role) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

/// The first widget of a given type in a depth-first walk.
pub fn first_widget_of_type<T: gtk4::glib::object::IsA<gtk4::Widget> + Clone>(
    widget: &gtk4::Widget,
) -> Option<T> {
    use gtk4::prelude::*;
    if let Some(t) = widget.downcast_ref::<T>() {
        return Some(t.clone());
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(t) = first_widget_of_type::<T>(&c) {
            return Some(t);
        }
        child = c.next_sibling();
    }
    None
}

/// True if a label with exactly `text` carries `class`.
pub fn has_label_with_class(widget: &gtk4::Widget, text: &str, class: &str) -> bool {
    use gtk4::prelude::*;
    if let Some(l) = widget.downcast_ref::<gtk4::Label>() {
        if l.text() == text && l.css_classes().iter().any(|c| c == class) {
            return true;
        }
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if has_label_with_class(&c, text, class) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

// ---------------------------------------------------------------------------
// Driving the app: the main loop, and the buttons a person would press
// ---------------------------------------------------------------------------

/// Run the GTK main loop for `time`, or until `done` holds. Whatever the app
/// does off the main thread arrives back through this loop, so a test that
/// presses a button waits here for what the press leads to.
pub fn pump_until(time: std::time::Duration, done: impl Fn() -> bool) -> bool {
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

/// Run the GTK main loop for `time`.
pub fn pump_for(time: std::time::Duration) {
    pump_until(time, || false);
}

/// How long a test waits for something the app does by itself. Far longer
/// than anything takes against a fake; a test that gets here has failed.
pub const SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

/// The first button labelled exactly `label` under `root`.
pub fn button_labelled(root: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    use gtk4::prelude::*;
    let mut found: Option<gtk4::Button> = None;
    for_each_button(root, &mut |b| {
        if found.is_none() && b.label().as_deref() == Some(label) {
            found = Some(b.clone());
        }
    });
    found
}

/// Press the button labelled `label`, waiting for it to be there and usable
/// first: the page it is on may still be on its way.
pub fn press(root: &gtk4::Widget, label: &str) {
    use gtk4::prelude::*;
    let ready = pump_until(SETTLE, || {
        button_labelled(root, label).is_some_and(|b| b.is_sensitive())
    });
    assert!(
        ready,
        "no usable button labelled {label:?}; the window says:\n{}",
        collect_widget_text(root).join("\n")
    );
    button_labelled(root, label)
        .expect("just found")
        .emit_clicked();
}

/// Everything the widget tree under `root` says, one string a line.
pub fn text_of(root: &gtk4::Widget) -> String {
    collect_widget_text(root).join("\n")
}

/// Wait until the tree under `root` says `needle`.
pub fn wait_for_text(root: &gtk4::Widget, needle: &str) {
    assert!(
        pump_until(SETTLE, || text_of(root).contains(needle)),
        "{needle:?} never appeared; the window says:\n{}",
        text_of(root)
    );
}

/// Something else the main loop has to keep doing: a timer that counts its
/// own turns, a hundred a second. A window that is frozen counts none, so
/// the count over a stretch of time says whether the loop was turning.
pub struct LoopTurns {
    turns: std::rc::Rc<std::cell::Cell<u32>>,
    source: Option<gtk4::glib::SourceId>,
}

impl LoopTurns {
    /// How often the timer is due.
    pub const EVERY: std::time::Duration = std::time::Duration::from_millis(10);

    pub fn start() -> Self {
        let turns = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let counted = std::rc::Rc::clone(&turns);
        let source = gtk4::glib::timeout_add_local(Self::EVERY, move || {
            counted.set(counted.get() + 1);
            gtk4::glib::ControlFlow::Continue
        });
        Self {
            turns,
            source: Some(source),
        }
    }

    /// The turns counted so far.
    pub fn so_far(&self) -> u32 {
        self.turns.get()
    }

    /// The fewest turns a loop that is alive counts in `time`: a fifth of
    /// what is due, which leaves room for a loaded machine and none for a
    /// loop that was held up for most of it.
    pub fn at_least(time: std::time::Duration) -> u32 {
        (time.as_millis() / Self::EVERY.as_millis() / 5) as u32
    }
}

impl Drop for LoopTurns {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            source.remove();
        }
    }
}
