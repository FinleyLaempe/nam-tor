// SPDX-License-Identifier: GPL-3.0-only
//! The camera preview on the enrollment capture page (issue #47).
//!
//! The person enrolling is told to centre their face and to move closer, and
//! cannot do either from words alone. So the capture page shows them what the
//! camera sees: a small grey picture, mirrored, refreshed several times a
//! second.
//!
//! This is the one place in the app that handles a picture, and it is here
//! on terms the daemon enforces and this module keeps to:
//!
//! - the daemon hands the picture to the connection that started the
//!   enrollment session and to nobody else, when that connection asks;
//! - it is 8-bit grey, at most 320 samples on a side, and the daemon holds it
//!   only while the session is capturing;
//! - here it goes from the reply into a texture and nowhere else: not into
//!   the view model, not to disk, not into a log line. The texture is dropped
//!   when the capture page is left.

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::PreferencesGroupExt;

use crate::client::PreviewFrame;
use crate::tr;

/// Size the picture asks for before it has a frame, in logical pixels: the
/// daemon's largest preview of a 16:9 sensor, so the page does not jump when
/// the first frame arrives.
pub const PREVIEW_WIDTH_PX: i32 = 320;
pub const PREVIEW_HEIGHT_PX: i32 = 180;

/// The frame as tightly packed RGB rows, flipped left to right.
///
/// Flipped, because the person is looking at themselves: when they move to
/// their left the picture has to move to the left of the screen, as in a
/// mirror. RGB, because a grey texture format needs a newer GTK than this
/// crate asks for. `None` for a frame whose samples do not fill
/// `width * height`.
pub fn mirrored_rgb(frame: &PreviewFrame) -> Option<Vec<u8>> {
    let width = frame.width as usize;
    let samples = width.checked_mul(frame.height as usize)?;
    if samples == 0 || frame.pixels.len() != samples {
        return None;
    }
    let mut rgb = Vec::with_capacity(samples * 3);
    for row in frame.pixels.chunks_exact(width) {
        for &grey in row.iter().rev() {
            rgb.extend_from_slice(&[grey, grey, grey]);
        }
    }
    Some(rgb)
}

/// The preview's group on the capture page: the picture and the line under
/// it that says what becomes of it.
///
/// Built once and kept for the life of the enrollment component. The capture
/// page is rebuilt on every progress poll; a picture rebuilt with it would
/// flash empty twice a second.
pub struct CameraPreview {
    group: adw::PreferencesGroup,
    picture: gtk4::Picture,
}

impl CameraPreview {
    pub fn new() -> Self {
        let group = adw::PreferencesGroup::new();
        group.update_property(&[gtk4::accessible::Property::Label(&tr("Camera preview"))]);

        // `can_shrink` keeps a frame larger than the request from pushing the
        // page wider; the aspect ratio is kept either way. The overflow is
        // hidden so that the card's rounded corners clip the picture too.
        let picture = gtk4::Picture::builder()
            .width_request(PREVIEW_WIDTH_PX)
            .height_request(PREVIEW_HEIGHT_PX)
            .can_shrink(true)
            .halign(gtk4::Align::Center)
            .overflow(gtk4::Overflow::Hidden)
            .css_classes(["card"])
            .build();
        picture.update_property(&[
            gtk4::accessible::Property::Label(&tr("Camera preview")),
            gtk4::accessible::Property::Description(&tr(
                "What the camera sees, mirrored, so you can center your face",
            )),
        ]);

        let note = gtk4::Label::builder()
            .label(tr(
                "This preview is only shown here, while you scan. It is not stored.",
            ))
            .css_classes(["dim-label", "caption"])
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .halign(gtk4::Align::Center)
            .build();

        let column = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .halign(gtk4::Align::Center)
            .build();
        column.append(&picture);
        column.append(&note);
        group.add(&column);

        Self { group, picture }
    }

    pub fn group(&self) -> &adw::PreferencesGroup {
        &self.group
    }

    /// Put `frame` on screen in place of the one before it. A frame that
    /// does not add up is passed over and the previous one stays.
    pub fn show(&self, frame: &PreviewFrame) {
        let (Some(rgb), Ok(width), Ok(height)) = (
            mirrored_rgb(frame),
            i32::try_from(frame.width),
            i32::try_from(frame.height),
        ) else {
            return;
        };
        let texture = gtk4::gdk::MemoryTexture::new(
            width,
            height,
            gtk4::gdk::MemoryFormat::R8g8b8,
            &glib::Bytes::from_owned(rgb),
            frame.width as usize * 3,
        );
        self.picture.set_paintable(Some(&texture));
    }

    /// Take the picture off the screen and let go of it.
    pub fn clear(&self) {
        self.picture.set_paintable(gtk4::gdk::Paintable::NONE);
    }
}

impl Default for CameraPreview {
    fn default() -> Self {
        Self::new()
    }
}
