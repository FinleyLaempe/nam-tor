// SPDX-License-Identifier: GPL-3.0-only
//! Dev-only: render the enrollment scan page so it can be looked at.
//!
//! Not shipped — `examples/` is not part of any package. It exists because
//! "guidance on how good the scan really is" is a visual claim, and the only
//! honest way to check a visual claim is to look at it. The wizard itself
//! always talks to the real daemon; this borrows the same component with a
//! fixed view so the page can be captured without a camera or a daemon.
//!
//! Run: cargo run -p namtor-ui --example scan_page -- [start|poor|angles|good|stopped|paused|review-ok|review-thin|setup|saving|error]
//!
//! With a second argument it writes the rendered page to that PNG and exits
//! instead of staying on screen:
//!
//! ```text
//! cargo run -p namtor-ui --example scan_page -- angles /tmp/angles.png
//! ```
//!
//! The capture renders the window's own widget tree through GTK's renderer —
//! it never reads the screen, so it cannot pick up anything else that happens
//! to be on the desktop, and it produces the same image with or without a
//! compositor in front of it.

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use namtor_ui::components::enrollment::EnrollmentViewComponent;
use namtor_ui::components::ReviewViewComponent;
use namtor_ui::view_model::{
    EnrollmentViewV3, ErrorView, GuidanceView, RecoveryHint, ReviewViewV3,
};

fn view(which: &str) -> EnrollmentViewV3 {
    let (q, bucket, div, seen, acc, g) = match which {
        "start" => (0, 0, 0, 0, 0, "capturing"),
        "poor" => (22, 0, 15, 40, 6, "better_lighting"),
        "angles" => (71, 2, 35, 160, 120, "insufficient_pose"),
        _ => (88, 2, 100, 300, 260, "looking_good"),
    };
    EnrollmentViewV3 {
        phase: "capturing".into(),
        quality_percent: q,
        diversity_percent: div,
        frames_seen: seen,
        frames_accepted: acc,
        frames_rejected: seen - acc,
        quality_bucket: bucket,
        guidance: GuidanceView::from_wire(g),
    }
}

/// A stand-in for what the camera sends while scanning: 320x180 grey, a
/// bright oval left of centre on a dark ground. On the page it has to appear
/// right of centre, because the preview is a mirror.
fn sample_preview() -> namtor_ui::client::PreviewFrame {
    let (width, height) = (320u32, 180u32);
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x as f32, y as f32)))
        .map(|(x, y)| {
            let (dx, dy) = ((x - 110.0) / 48.0, (y - 90.0) / 64.0);
            let inside = 1.0 - (dx * dx + dy * dy);
            (40.0 + 180.0 * inside.clamp(0.0, 1.0)) as u8
        })
        .collect();
    namtor_ui::client::PreviewFrame {
        width,
        height,
        pixels,
    }
}

/// Render `window`'s widget tree to `path` as a PNG.
fn capture(window: &adw::ApplicationWindow, path: &str) -> Result<(), String> {
    use gtk4::prelude::*;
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
    let texture = renderer.render_texture(&node, None);
    texture
        .save_to_png(path)
        .map_err(|e| format!("write {path}: {e}"))
}

fn review(which: &str) -> ReviewViewV3 {
    if which == "review-thin" {
        ReviewViewV3 {
            ready_to_save: false,
            quality_percent: 41,
            diversity_percent: 30,
            frames_accepted: 22,
            guidance: GuidanceView::from_wire("insufficient_pose"),
        }
    } else {
        ReviewViewV3 {
            ready_to_save: true,
            quality_percent: 88,
            diversity_percent: 100,
            frames_accepted: 260,
            guidance: GuidanceView::from_wire("looking_good"),
        }
    }
}

fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "angles".into());
    let png = std::env::args().nth(2);
    let app = adw::Application::builder()
        .application_id("org.namtor.ScanPagePreview")
        .build();
    app.connect_activate(move |app| {
        let mut comp = EnrollmentViewComponent::new();
        let mut rev = ReviewViewComponent::new();
        let page: adw::PreferencesPage = match which.as_str() {
            w if w.starts_with("review") => rev.render(&review(w), || {}, || {}, || {}, false),
            "setup" => comp.render(None, true, |_| {}, || {}, || {}),
            "saving" => comp.render_saving(),
            // Stopped by the person, and stopped by the daemon because the
            // scan was not being watched (issue #57).
            "stopped" => comp.render_stopped(Some(&view("good")), None, None, || {}, || {}, || {}),
            "paused" => comp.render_stopped(
                Some(&view("angles")),
                None,
                Some(namtor_ui::ScanPause::Unwatched),
                || {},
                || {},
                || {},
            ),
            "error" => comp.render_error(
                "camera is busy: in use by another program",
                Some(&ErrorView {
                    title: "Camera is busy".into(),
                    detail: "Another program has the camera open.".into(),
                    recovery: Some(RecoveryHint {
                        title: "Another program is using the camera".into(),
                        steps: vec![
                            "Close any video call, camera app, or recorder that has the \
                             camera open"
                                .into(),
                            "Find what is holding it: fuser -v /dev/video*".into(),
                            "Then press Try Again".into(),
                        ],
                    }),
                }),
                || {},
                || {},
            ),
            w => comp.render(Some(&view(w)), true, |_| {}, || {}, || {}),
        }
        .clone();
        // The capture states get a picture, as they do in the app once the
        // first frame has arrived; `start` is the moment before that. The
        // other pages have no preview to fill.
        if !matches!(which.as_str(), "start" | "stopped" | "paused") {
            comp.show_preview(&sample_preview());
        }
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .default_width(480)
            .default_height(760)
            .title("Nam-tor — scan page")
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.set_content(Some(&page));
        window.set_content(Some(&toolbar));
        window.present();

        // Capture once the window has been through a frame, so it has a size
        // and the page has been laid out.
        if let Some(path) = png.clone() {
            let win = window.clone();
            let app = app.clone();
            // Retry rather than fail: how many frames the window needs before
            // it paints depends on the compositor, so a fixed delay is a
            // race. Losing it produced "the page rendered to nothing" for one
            // state out of six, intermittently.
            let tries = std::cell::Cell::new(0u32);
            glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
                tries.set(tries.get() + 1);
                match capture(&win, &path) {
                    Ok(()) => {
                        println!("wrote {path}");
                        app.quit();
                        glib::ControlFlow::Break
                    }
                    Err(e) if tries.get() < 40 => {
                        let _ = e;
                        glib::ControlFlow::Continue
                    }
                    Err(e) => {
                        eprintln!("capture failed after {} tries: {e}", tries.get());
                        app.quit();
                        glib::ControlFlow::Break
                    }
                }
            });
        }
    });
    app.run_with_args::<&str>(&[]);
}
