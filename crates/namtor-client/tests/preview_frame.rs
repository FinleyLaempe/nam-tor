// SPDX-License-Identifier: GPL-3.0-only
//! The enrollment preview on the client side (issue #47): what a reply from
//! `org.namtor.Preview1.GetFrame` turns into, and what the fake shows.
//!
//! The call itself is driven over a real bus in
//! `connect_activates_the_daemon.rs`.

use namtor_client::fake::FakeManagerClient;
use namtor_client::types::{ManagerError, PreviewFrame, SessionId};
use namtor_client::ManagerClient;

/// `0, 0, []` is how the daemon says "no frame", and it is not a frame of no
/// size.
#[test]
fn the_empty_reply_is_no_frame() {
    assert_eq!(PreviewFrame::from_wire(0, 0, Vec::new()), Ok(None));
}

#[test]
fn a_reply_with_one_sample_per_position_is_a_frame() {
    let frame = PreviewFrame::from_wire(3, 2, vec![1, 2, 3, 4, 5, 6])
        .expect("well formed")
        .expect("a frame");
    assert_eq!((frame.width, frame.height), (3, 2));
    assert_eq!(frame.pixels, [1, 2, 3, 4, 5, 6]);
}

/// Whatever draws the frame indexes `pixels` by `width` and `height`. A reply
/// that does not add up is refused here, once, instead of being trusted by
/// each of them.
#[test]
fn a_reply_that_does_not_add_up_is_an_error_not_a_frame() {
    for (width, height, samples) in [(3, 2, 5), (3, 2, 7), (0, 2, 6), (3, 0, 6), (0, 0, 1)] {
        let reply = PreviewFrame::from_wire(width, height, vec![0; samples]);
        assert!(
            matches!(reply, Err(ManagerError::Transport(_))),
            "{width}x{height} with {samples} samples: {reply:?}"
        );
    }
}

/// The fake has a picture for a v3 session exactly as long as the daemon
/// would: while it is capturing.
#[test]
fn the_fake_shows_a_preview_only_while_its_session_captures() {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment_v3(1000, "Alice").expect("start");

    assert_eq!(
        fake.preview_frame(&session),
        Ok(Some(FakeManagerClient::synthetic_preview()))
    );

    fake.stop_enrollment_v3(&session.0).expect("stop");
    assert_eq!(fake.preview_frame(&session), Ok(None), "stopped");

    fake.resume_enrollment_v3(&session.0).expect("resume");
    assert!(matches!(fake.preview_frame(&session), Ok(Some(_))));

    fake.cancel_enrollment_v3(&session.0).expect("cancel");
    assert_eq!(fake.preview_frame(&session), Ok(None), "cancelled");

    let unknown = fake.preview_frame(&SessionId("no-such-session".into()));
    assert!(
        matches!(unknown, Err(ManagerError::SessionNotFound(_))),
        "{unknown:?}"
    );
}
