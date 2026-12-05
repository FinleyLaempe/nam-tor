// SPDX-License-Identifier: GPL-3.0-only
//! The camera preview on the enrollment capture page (issue #47).
//!
//! The person enrolling has to be able to see where their face is. These
//! tests cover the three things that can go wrong on this side of the bus:
//! the picture is not there, it is the wrong way round, or it is still there
//! after the scan.

mod common;

use gtk4::prelude::*;
use namtor_ui::client::PreviewFrame;
use namtor_ui::components::preview::{mirrored_rgb, PREVIEW_HEIGHT_PX, PREVIEW_WIDTH_PX};
use namtor_ui::components::EnrollmentViewComponent;
use namtor_ui::fake::FakeManagerClient;
use namtor_ui::view_model::EnrollmentViewV3;
use namtor_ui::{EnrollmentState, ProfilePresenter};

fn capturing(seen: u32) -> EnrollmentViewV3 {
    EnrollmentViewV3 {
        phase: "capturing".into(),
        quality_percent: 60,
        diversity_percent: 30,
        frames_seen: seen,
        frames_accepted: seen,
        frames_rejected: 0,
        quality_bucket: 1,
        guidance: "capturing".into(),
    }
}

/// 4x2, bright on the left edge and dark on the right.
fn bright_on_the_left() -> PreviewFrame {
    PreviewFrame {
        width: 4,
        height: 2,
        pixels: vec![240, 160, 80, 0, 240, 160, 80, 0],
    }
}

fn render_capture(component: &mut EnrollmentViewComponent, seen: u32) -> gtk4::Widget {
    component
        .render(Some(&capturing(seen)), false, |_| {}, || {}, || {})
        .clone()
        .upcast()
}

fn pictures(root: &gtk4::Widget) -> usize {
    common::count_widgets_of_type::<gtk4::Picture>(root)
}

fn the_picture(root: &gtk4::Widget) -> gtk4::Picture {
    common::first_widget_of_type::<gtk4::Picture>(root).expect("a picture on the capture page")
}

/// The first `AdwPreferencesGroup` in the page, which is the one at the top.
fn first_group(root: &gtk4::Widget) -> libadwaita::PreferencesGroup {
    common::first_widget_of_type::<libadwaita::PreferencesGroup>(root).expect("a group")
}

// ---------------------------------------------------------------------------
// The conversion: grey to RGB, mirrored
// ---------------------------------------------------------------------------

/// The picture is a mirror. A frame that is bright along its left edge has
/// to be handed to the texture bright along its right edge.
#[test]
fn a_bright_left_edge_ends_up_on_the_right() {
    let rgb = mirrored_rgb(&bright_on_the_left()).expect("a well-formed frame");

    assert_eq!(rgb.len(), 4 * 2 * 3, "three bytes a sample");
    for row in rgb.chunks(4 * 3) {
        assert_eq!(
            &row[..3],
            &[0, 0, 0],
            "the left of the row is the dark edge"
        );
        assert_eq!(
            &row[9..],
            &[240, 240, 240],
            "the right of the row is the bright edge"
        );
        assert_eq!(
            row,
            &[0, 0, 0, 80, 80, 80, 160, 160, 160, 240, 240, 240],
            "grey, so the three channels are equal, in reversed column order"
        );
    }
}

/// Rows stay where they are: mirrored, not turned upside down.
#[test]
fn mirroring_does_not_swap_the_rows() {
    let frame = PreviewFrame {
        width: 2,
        height: 2,
        pixels: vec![10, 20, 30, 40],
    };
    assert_eq!(
        mirrored_rgb(&frame).expect("frame"),
        [20, 20, 20, 10, 10, 10, 40, 40, 40, 30, 30, 30]
    );
}

/// A frame whose samples do not fill its size is not drawn at all. Indexing
/// it on trust would be a panic, and this app aborts on a panic.
#[test]
fn a_frame_that_does_not_add_up_is_not_converted() {
    for (width, height, samples) in [(4, 2, 7), (4, 2, 9), (0, 0, 0), (4, 0, 0)] {
        let frame = PreviewFrame {
            width,
            height,
            pixels: vec![0; samples],
        };
        assert_eq!(
            mirrored_rgb(&frame),
            None,
            "{width}x{height}, {samples} samples"
        );
    }
}

// ---------------------------------------------------------------------------
// The capture page
// ---------------------------------------------------------------------------

#[test]
fn the_capture_page_has_the_preview_at_the_top() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);

        assert_eq!(pictures(&page), 1, "one picture on the capture page");
        let picture = the_picture(&page);
        assert!(
            picture.is_ancestor(&first_group(&page)),
            "the picture is in the group at the top of the page"
        );
        assert_eq!(
            (picture.width_request(), picture.height_request()),
            (PREVIEW_WIDTH_PX, PREVIEW_HEIGHT_PX),
            "room is kept for it before the first frame arrives"
        );
        assert!(
            gtk4::test_accessible_has_property(&picture, gtk4::AccessibleProperty::Label),
            "a screen reader must be told what the picture is"
        );
    });
}

/// Showing somebody a picture of themselves comes with saying what happens
/// to it.
#[test]
fn the_capture_page_says_the_preview_is_not_stored() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);
        let text = common::collect_widget_text(&page).join("\n");
        assert!(
            text.contains("only shown here") && text.contains("not stored"),
            "the page must say the preview is only shown here and not stored, got:\n{text}"
        );
    });
}

#[test]
fn a_frame_gives_the_picture_a_paintable_of_that_size() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);
        let picture = the_picture(&page);
        assert!(picture.paintable().is_none(), "no frame yet, nothing drawn");

        component.show_preview(&bright_on_the_left());

        let paintable = picture.paintable().expect("the frame is on the picture");
        assert_eq!(
            (paintable.intrinsic_width(), paintable.intrinsic_height()),
            (4, 2)
        );
    });
}

/// The same check as `a_bright_left_edge_ends_up_on_the_right`, on what GTK
/// was actually given: read back out of the texture, the bright edge is on
/// the right. Catches a wrong stride or format, which the conversion alone
/// cannot.
#[test]
fn the_texture_on_the_picture_is_the_mirrored_frame() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);
        component.show_preview(&bright_on_the_left());

        let texture = the_picture(&page)
            .paintable()
            .and_downcast::<gtk4::gdk::Texture>()
            .expect("a texture");
        // Cairo ARGB32, native endian: one little-endian word per sample,
        // which reads as B, G, R, A.
        let mut argb = vec![0u8; 4 * 4 * 2];
        texture.download(&mut argb, 4 * 4);

        for row in argb.chunks(4 * 4) {
            assert_eq!(&row[..4], &[0, 0, 0, 255], "left of the row: dark, opaque");
            assert_eq!(
                &row[12..],
                &[240, 240, 240, 255],
                "right of the row: bright"
            );
        }
    });
}

/// The capture page is rebuilt on every progress poll. The picture must be
/// the same widget afterwards, still showing its frame: a rebuilt one would
/// flash empty twice a second.
#[test]
fn the_picture_survives_a_re_render_of_the_capture_page() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);
        let before = the_picture(&page);
        component.show_preview(&bright_on_the_left());
        let shown = before.paintable().expect("frame shown");

        let page = render_capture(&mut component, 2);

        assert_eq!(pictures(&page), 1, "still one picture");
        let after = the_picture(&page);
        assert_eq!(after, before, "the same widget, not a new one");
        assert_eq!(after.paintable(), Some(shown), "still showing its frame");
        assert!(
            after.is_ancestor(&first_group(&page)),
            "and still at the top of the page"
        );
    });
}

/// A malformed frame leaves the last good one on screen.
#[test]
fn a_frame_that_does_not_add_up_changes_nothing() {
    common::run_gtk_test(|| {
        let mut component = EnrollmentViewComponent::new();
        let page = render_capture(&mut component, 1);
        component.show_preview(&bright_on_the_left());
        let shown = the_picture(&page).paintable();

        component.show_preview(&PreviewFrame {
            width: 4,
            height: 2,
            pixels: vec![0; 3],
        });

        assert_eq!(the_picture(&page).paintable(), shown);
    });
}

/// When the scan is not capturing, there is no picture on the page and none
/// kept behind it: not on the stopped page, the error page, the saving page,
/// or back at the name entry.
#[test]
fn leaving_the_capture_page_takes_the_picture_away() {
    common::run_gtk_test(|| {
        type Leave = fn(&mut EnrollmentViewComponent) -> gtk4::Widget;
        let ways_out: [(&str, Leave); 4] = [
            ("stopped", |c| {
                c.render_stopped(Some(&capturing(3)), None, None, || {}, || {}, || {})
                    .clone()
                    .upcast()
            }),
            ("error", |c| {
                c.render_error("camera lost", None, || {}, || {})
                    .clone()
                    .upcast()
            }),
            ("saving", |c| c.render_saving().clone().upcast()),
            ("setup", |c| {
                c.render(None, false, |_| {}, || {}, || {}).clone().upcast()
            }),
        ];
        for (name, leave) in ways_out {
            let mut component = EnrollmentViewComponent::new();
            let page = render_capture(&mut component, 1);
            let picture = the_picture(&page);
            component.show_preview(&bright_on_the_left());
            assert!(picture.paintable().is_some());

            let page = leave(&mut component);

            assert_eq!(pictures(&page), 0, "{name}: no picture on the page");
            assert!(
                picture.paintable().is_none(),
                "{name}: the last frame must not be kept"
            );

            // And a new scan starts with an empty picture, at the top again.
            let page = render_capture(&mut component, 1);
            assert_eq!(pictures(&page), 1, "{name}: capturing again");
            assert!(the_picture(&page).paintable().is_none(), "{name}");
            assert!(
                the_picture(&page).is_ancestor(&first_group(&page)),
                "{name}"
            );
        }
    });
}

// ---------------------------------------------------------------------------
// The presenter
// ---------------------------------------------------------------------------

/// The presenter fetches the picture for the session it is capturing, and
/// for nothing else.
#[test]
fn the_presenter_has_a_preview_only_while_it_is_capturing() {
    let mut presenter = ProfilePresenter::new(FakeManagerClient::new(), 1000);
    assert_eq!(presenter.preview_frame_v3(), None, "no scan, no picture");

    presenter.start_enrollment_v3("Alice");
    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing
    );
    assert_eq!(
        presenter.preview_frame_v3(),
        Some(FakeManagerClient::synthetic_preview())
    );

    presenter.stop_enrollment_v3();
    assert_eq!(presenter.preview_frame_v3(), None, "stopped");

    presenter.resume_enrollment_v3();
    assert!(presenter.preview_frame_v3().is_some(), "capturing again");

    presenter.cancel_enrollment_v3();
    assert_eq!(presenter.preview_frame_v3(), None, "cancelled");
}

/// A preview that cannot be fetched is no preview. It is not the preview's
/// job to report a dead daemon: the progress poll does that, and a second
/// error path would race it.
#[test]
fn a_preview_that_cannot_be_fetched_is_not_an_error() {
    let mut presenter = ProfilePresenter::new(FakeManagerClient::new(), 1000);
    presenter.start_enrollment_v3("Alice");
    presenter
        .client()
        .set_mode(namtor_ui::fake::Mode::DaemonDown("gone".into()));

    assert_eq!(presenter.preview_frame_v3(), None);

    assert_eq!(
        presenter.model().enrollment_state,
        EnrollmentState::Capturing,
        "the state machine is the poll's to change"
    );
    assert!(presenter.model().error.is_none());
}

// ---------------------------------------------------------------------------
// The app: the refresh timer and its life
// ---------------------------------------------------------------------------

/// Run the GTK main loop for `time`, or until `done` holds.
fn pump_until(time: std::time::Duration, done: impl Fn() -> bool) -> bool {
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

fn pump_for(time: std::time::Duration) {
    pump_until(time, || false);
}

fn click(root: &gtk4::Widget, label: &str) {
    let mut found: Option<gtk4::Button> = None;
    common::for_each_button(root, &mut |b| {
        if found.is_none() && b.label().as_deref() == Some(label) {
            found = Some(b.clone());
        }
    });
    found
        .unwrap_or_else(|| panic!("no button labelled {label:?}"))
        .emit_clicked();
}

/// The whole path the settings app takes, against a real D-Bus connection:
/// starting a scan starts the refresh, the picture is filled in and kept
/// through the page's own re-renders, and stopping the scan ends the refresh
/// and takes the picture away.
///
/// The progress poll on this page once multiplied until the app froze, so
/// the timer's life is checked by what it does on the wire: it has to ask
/// several times a second while the scan runs, and has to stop asking.
#[test]
fn the_app_refreshes_the_preview_while_scanning_and_stops_when_the_scan_does() {
    use namtor_client::fake_bus::FakeBus;
    use namtor_ui::app::AppController;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    common::run_gtk_test(|| {
        let bus = FakeBus::spawn().expect("spawn fake bus");
        let requests = bus.preview_requests();
        let app = libadwaita::Application::builder()
            .application_id("org.namtor.test.camerapreview")
            .build();
        let _guard = app.hold();
        let rc = AppController::new_online_for_test(&app, bus.client);
        let root: gtk4::Widget = rc.borrow().shell_for_test().window().clone().upcast();

        click(&root, "_Enroll Face");
        assert_eq!(pictures(&root), 0, "no preview while the name is asked for");
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        common::first_widget_of_type::<libadwaita::EntryRow>(&root)
            .expect("the name entry")
            .set_text("Alice");
        click(&root, "_Start Enrollment");

        // Scanning: the picture is there and is filled in without anybody
        // touching the page. The daemon is asked to start off the GTK
        // thread, so the page comes up when the main loop has its answer.
        assert!(
            pump_until(Duration::from_secs(5), || pictures(&root) == 1),
            "the capture page shows the preview"
        );
        let picture = the_picture(&root);
        assert!(
            pump_until(Duration::from_secs(3), || picture.paintable().is_some()),
            "the preview was never filled in"
        );
        let paintable = picture.paintable().expect("a frame");
        assert_eq!(
            (paintable.intrinsic_width(), paintable.intrinsic_height()),
            (4, 2),
            "the fake's frame"
        );

        // Long enough for the 500 ms progress poll to rebuild the page more
        // than once. The picture is refreshed several times in that time, and
        // is the same widget throughout.
        let before = requests.load(Ordering::SeqCst);
        pump_for(Duration::from_millis(1200));
        let asked = requests.load(Ordering::SeqCst) - before;
        // Twelve are due. Fewer is a slow machine; more is a second timer.
        assert!(
            (4..=14).contains(&asked),
            "about ten refreshes a second are expected, one timer's worth: {asked} in 1.2 s"
        );
        assert_eq!(pictures(&root), 1);
        assert_eq!(the_picture(&root), picture, "not rebuilt with the page");
        assert!(picture.paintable().is_some(), "and never emptied");

        // Stopped: no picture, and nobody asking for one.
        click(&root, "_Stop and review");
        assert!(
            pump_until(Duration::from_secs(5), || pictures(&root) == 0),
            "the stopped page has no preview"
        );
        assert!(picture.paintable().is_none(), "the last frame is let go");
        pump_for(Duration::from_millis(300));
        let after_stop = requests.load(Ordering::SeqCst);
        pump_for(Duration::from_millis(500));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            after_stop,
            "the refresh must end with the scan"
        );

        assert!(
            rc.try_borrow().is_ok(),
            "the controller is not left borrowed"
        );
    });
}
