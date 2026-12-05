// SPDX-License-Identifier: GPL-3.0-only
//! A daemon that stops answering must cost its caller an error, not the rest
//! of the afternoon (issue #45).
//!
//! zbus waits for a reply for ever unless the connection is given a limit.
//! The settings app called the daemon on its main thread, so a daemon that
//! was alive and stuck left a window that never painted again.

use std::time::{Duration, Instant};

use namtor_client::dbus_client::METHOD_TIMEOUT;
use namtor_client::fake_bus::FakeBus;
use namtor_client::types::ManagerError;
use namtor_client::ManagerClient;

/// The connection's limit, for a test that cannot wait for the real one.
const LIMIT: Duration = Duration::from_millis(300);

#[test]
fn a_daemon_that_does_not_answer_is_an_error_and_not_a_hang() {
    let bus = FakeBus::spawn_with_method_timeout(LIMIT).expect("spawn fake bus");
    // Far longer than the limit, and short enough that the fake is free
    // again before the test binary is done with it.
    bus.set_delay("Manager.GetStatus", Duration::from_secs(2));

    let asked = Instant::now();
    let answer = bus.client.get_status();
    let waited = asked.elapsed();

    assert!(
        waited >= LIMIT,
        "gave up before the limit: {waited:?} of {LIMIT:?}"
    );
    assert!(
        waited < Duration::from_millis(1500),
        "waited for the answer after all: {waited:?}"
    );
    // The daemon is there and silent. That is the daemon being unavailable,
    // with the remedy that goes with it, and not "dbus transport error: I/O
    // error: timed out".
    match answer {
        Err(ManagerError::DaemonUnavailable(detail)) => assert!(
            detail.contains("did not answer"),
            "the detail has to say what happened: {detail}"
        ),
        other => panic!("expected DaemonUnavailable, got {other:?}"),
    }
}

/// A call that is answered in time is not touched by the limit.
#[test]
fn a_daemon_that_answers_in_time_is_heard() {
    let bus = FakeBus::spawn_with_method_timeout(LIMIT).expect("spawn fake bus");
    bus.set_delay("Manager.GetStatus", LIMIT / 3);

    assert!(bus.client.get_status().is_ok());
}

/// The daemon gives the person 120 s to answer the password dialog and says
/// so itself when they do not. A client that gave up first would report a
/// silent daemon for an unlock that was merely slow.
#[test]
fn the_limit_outlasts_the_longest_wait_the_daemon_allows() {
    let unlock_dialog = Duration::from_secs(120);
    assert!(
        METHOD_TIMEOUT >= unlock_dialog + Duration::from_secs(20),
        "{METHOD_TIMEOUT:?} leaves no room after the {unlock_dialog:?} of an unlock dialog"
    );
}
