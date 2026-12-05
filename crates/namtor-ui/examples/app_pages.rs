// SPDX-License-Identifier: GPL-3.0-only
//! Dev-only: render the settings app's three pages so they can be looked at.
//!
//! Not shipped — `examples/` is not part of any package. "A clean and
//! polished UI" is a visual claim, and the honest way to check one is to look
//! at it. The wizard always talks to the real daemon; this borrows the same
//! controller with `namtor_client::fake_bus::FakeBus` behind it, so the pages
//! render with real data and no daemon, camera or root.
//!
//! Run: `cargo run -p namtor-ui --example app_pages -- <out-dir>`
//!
//! Each capture renders the window's own widget tree through GTK's renderer.
//! It never reads the screen, so it cannot pick up anything else on the
//! desktop, and it gives the same image with or without a compositor.

use gtk4::prelude::*;
use libadwaita as adw;
use namtor_client::fake_bus::FakeBus;
use namtor_ui::app::AppController;
use namtor_ui::shell::Destination;
use namtor_ui::ManagerClient;

fn capture(window: &adw::ApplicationWindow, path: &str) -> Result<(), String> {
    let widget: &gtk4::Widget = window.upcast_ref();
    let paintable = gtk4::WidgetPaintable::new(Some(widget));
    let (w, h) = (widget.width() as f64, widget.height() as f64);
    if w <= 0.0 || h <= 0.0 {
        return Err(format!("window has no size yet ({w}x{h})"));
    }
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, w, h);
    let node = snapshot.to_node().ok_or("the page rendered to nothing")?;
    let renderer = widget
        .native()
        .and_then(|n| n.renderer())
        .ok_or("no renderer: the window is not realized")?;
    renderer
        .render_texture(&node, None)
        .save_to_png(path)
        .map_err(|e| format!("write {path}: {e}"))
}

/// The "Test recognition" button, if the page has one.
fn test_button(widget: &gtk4::Widget) -> Option<gtk4::Button> {
    if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
        if button.label().as_deref() == Some("_Test") {
            return Some(button.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(found) = test_button(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let app = adw::Application::builder()
        .application_id("org.namtor.AppPagesPreview")
        .build();
    let failed_all = std::rc::Rc::new(std::cell::Cell::new(false));
    let failed_main = std::rc::Rc::clone(&failed_all);

    app.connect_activate(move |app| {
        let bus = FakeBus::spawn().expect("fake bus");
        // The fake starts with no profiles, and an empty list is one row
        // saying so — not the page anyone needs to look at.
        for name in ["Everyday", "Glasses"] {
            let session = bus.client.start_enrollment(1000, name).expect("start");
            bus.client.commit_profile(&session).expect("commit");
        }

        // A second client for the controller, so that the bus itself can be
        // kept: the recognition test below is answered after this closure
        // has returned, and a dropped bus answers nothing.
        let rc = AppController::new_online_for_test(app, bus.observer());
        let window = rc.borrow().shell_for_test().window().clone();
        // NAMTOR_PREVIEW_SIZE=360x780 renders at the narrowest width the
        // adaptive layout claims to support.
        let (w, h) = std::env::var("NAMTOR_PREVIEW_SIZE")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once('x')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .unwrap_or((560, 820));
        window.set_default_size(w, h);
        window.present();

        let out = out.clone();
        let rc2 = std::rc::Rc::clone(&rc);
        let app2 = app.clone();
        // Wait for the window to actually paint before walking the pages;
        // how many frames that takes depends on the compositor.
        let tries = std::cell::Cell::new(0u32);
        let failed2 = std::rc::Rc::clone(&failed_all);
        glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
            let _bus = &bus;
            let failed = &failed2;
            tries.set(tries.get() + 1);
            let ready = {
                let w: &gtk4::Widget = window.upcast_ref();
                w.width() > 0 && w.height() > 0 && w.is_mapped()
            };
            if !ready && tries.get() < 40 {
                return glib::ControlFlow::Continue;
            }
            for dest in Destination::all() {
                rc2.borrow_mut().shell_for_test_mut().set_destination(dest);
                // Let the stack settle on the new page before capturing.
                while glib::MainContext::default().iteration(false) {}
                let path = format!("{out}/page-{}.png", dest.name());
                // How many frames a freshly shown page needs before it paints
                // depends on the compositor: keep pumping and retry.
                let mut result = capture(&window, &path);
                for _ in 0..40 {
                    if result.is_ok() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    while glib::MainContext::default().iteration(false) {}
                    result = capture(&window, &path);
                }
                match result {
                    Ok(()) => println!("wrote {path}"),
                    Err(e) => {
                        eprintln!("capture {path} failed: {e}");
                        failed.set(true);
                    }
                }
            }
            // The Profiles page once more, with the outcome of a recognition
            // test on it (issue #51): the fake recognises its user.
            rc2.borrow_mut()
                .shell_for_test_mut()
                .set_destination(Destination::Profiles);
            if let Some(test) = test_button(window.upcast_ref()) {
                test.emit_clicked();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !test.is_sensitive() && std::time::Instant::now() < deadline {
                    while glib::MainContext::default().iteration(false) {}
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                while glib::MainContext::default().iteration(false) {}
                let path = format!("{out}/page-profiles-tested.png");
                match capture(&window, &path) {
                    Ok(()) => println!("wrote {path}"),
                    Err(e) => {
                        eprintln!("capture {path} failed: {e}");
                        failed.set(true);
                    }
                }
            }
            // The pages that stand in for the app while the daemon is being
            // reached and when it cannot be used (issues #45, #58, #60). They
            // replace the content of every destination, so they come last.
            type Gate = fn(&mut namtor_ui::shell::Shell);
            let gates: [(&str, Gate); 7] = [
                ("connecting", |shell| shell.show_connecting()),
                ("authenticating", |shell| shell.show_authenticating()),
                ("locked", |shell| shell.show_locked(|| {})),
                ("locked-again", |shell| shell.show_locked_again(|| {})),
                ("no-dialog", |shell| {
                    shell.show_unlock_unavailable(
                        "no authentication agent is running in this session",
                        || {},
                    )
                }),
                ("other-version", |shell| {
                    shell.show_version_mismatch(
                        "the daemon does not export org.namtor.Access1",
                        || {},
                    )
                }),
                ("offline", |shell| {
                    shell.show_offline(
                        "daemon unavailable: the daemon did not answer in time",
                        || {},
                    )
                }),
            ];
            for (name, show) in gates {
                show(rc2.borrow_mut().shell_for_test_mut());
                while glib::MainContext::default().iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(100));
                while glib::MainContext::default().iteration(false) {}
                let path = format!("{out}/gate-{name}.png");
                match capture(&window, &path) {
                    Ok(()) => println!("wrote {path}"),
                    Err(e) => {
                        eprintln!("capture {path} failed: {e}");
                        failed.set(true);
                    }
                }
            }
            app2.quit();
            glib::ControlFlow::Break
        });
    });
    app.run_with_args::<&str>(&[]);
    if failed_main.get() {
        std::process::exit(1);
    }
}
