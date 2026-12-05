// SPDX-License-Identifier: GPL-3.0-only
//! The recognition test on the client side (issue #51): what a reply from
//! `org.namtor.Test1.Recognize` turns into, and what the fake answers.
//!
//! The call itself is driven over a real bus in
//! `connect_activates_the_daemon.rs`.

use namtor_client::fake::{FakeManagerClient, Mode};
use namtor_client::types::{LivenessCheck, ManagerError, RecognitionReport, RecognitionVerdict};
use namtor_client::ManagerClient;

#[test]
fn a_reply_in_the_daemons_words_is_a_report() {
    let report = RecognitionReport::from_wire("match", 71, 36, "passed").expect("well formed");
    assert_eq!(report.verdict, RecognitionVerdict::Match);
    assert_eq!(report.similarity_percent, 71);
    assert_eq!(report.accept_from_percent, 36);
    assert_eq!(report.liveness, LivenessCheck::Passed);
}

/// Every word the daemon can send has a meaning here, and the same one.
#[test]
fn every_verdict_and_every_liveness_word_is_understood() {
    for (word, verdict) in [
        ("match", RecognitionVerdict::Match),
        ("no_match", RecognitionVerdict::NoMatch),
        ("no_face", RecognitionVerdict::NoFace),
        ("no_profile", RecognitionVerdict::NoProfile),
    ] {
        let report = RecognitionReport::from_wire(word, 0, 36, "not_checked").expect(word);
        assert_eq!(report.verdict, verdict, "{word}");
    }
    for (word, liveness) in [
        ("passed", LivenessCheck::Passed),
        ("failed", LivenessCheck::Failed),
        ("not_checked", LivenessCheck::NotChecked),
    ] {
        let report = RecognitionReport::from_wire("no_match", 0, 36, word).expect(word);
        assert_eq!(report.liveness, liveness, "{word}");
    }
}

/// A word this build does not know is not guessed at. Showing "Recognised"
/// for a verdict that was something else would be the worst reading of it.
#[test]
fn a_reply_in_unknown_words_is_an_error_not_a_report() {
    for (verdict, liveness) in [
        ("maybe", "passed"),
        ("", "passed"),
        ("Match", "passed"),
        ("match", "probably"),
        ("match", ""),
    ] {
        let reply = RecognitionReport::from_wire(verdict, 50, 36, liveness);
        assert!(
            matches!(reply, Err(ManagerError::Transport(_))),
            "{verdict:?}/{liveness:?}: {reply:?}"
        );
    }
}

/// The two numbers are percentages. A reply outside 0–100 is a daemon this
/// client does not understand.
#[test]
fn a_percentage_over_a_hundred_is_an_error() {
    for (similarity, accept_from) in [(101, 36), (71, 101), (u32::MAX, 36)] {
        let reply = RecognitionReport::from_wire("match", similarity, accept_from, "passed");
        assert!(
            matches!(reply, Err(ManagerError::Transport(_))),
            "{similarity}/{accept_from}: {reply:?}"
        );
    }
}

/// With nothing enrolled the daemon has nothing to compare with, and neither
/// has the fake.
#[test]
fn the_fake_has_no_profile_to_test_until_one_is_enrolled() {
    let fake = FakeManagerClient::new();

    let report = fake.test_recognition(1000).expect("a report");

    assert_eq!(report.verdict, RecognitionVerdict::NoProfile);
    assert_eq!(report.liveness, LivenessCheck::NotChecked);
    assert_eq!(report.similarity_percent, 0);
}

fn fake_with_a_profile() -> FakeManagerClient {
    let fake = FakeManagerClient::new();
    let session = fake.start_enrollment(1000, "Alice").expect("start");
    fake.commit_profile(&session).expect("commit");
    fake
}

#[test]
fn the_fake_recognises_an_enrolled_user_by_default() {
    let fake = fake_with_a_profile();

    let report = fake.test_recognition(1000).expect("a report");

    assert_eq!(report, FakeManagerClient::recognised());
    assert_eq!(report.verdict, RecognitionVerdict::Match);
    assert_eq!(fake.recognition_calls(), 1);
}

/// A test can script what the next test finds.
#[test]
fn the_fake_answers_what_it_is_told_to() {
    let fake = fake_with_a_profile();
    let not_recognised = RecognitionReport {
        verdict: RecognitionVerdict::NoMatch,
        similarity_percent: 22,
        accept_from_percent: 36,
        liveness: LivenessCheck::Passed,
    };

    fake.set_recognition_result(Ok(not_recognised));
    assert_eq!(fake.test_recognition(1000), Ok(not_recognised));

    fake.set_recognition_result(Err(ManagerError::CameraBusy("in use".into())));
    assert_eq!(
        fake.test_recognition(1000),
        Err(ManagerError::CameraBusy("in use".into()))
    );
    assert_eq!(fake.recognition_calls(), 2);
}

/// The failure modes every other call honours apply to this one too.
#[test]
fn the_fake_fails_a_test_the_way_it_fails_everything_else() {
    let fake = fake_with_a_profile();

    fake.set_mode(Mode::DaemonDown("gone".into()));
    assert!(matches!(
        fake.test_recognition(1000),
        Err(ManagerError::DaemonUnavailable(_))
    ));

    fake.set_mode(Mode::CameraBusy("in use by another program".into()));
    assert!(matches!(
        fake.test_recognition(1000),
        Err(ManagerError::CameraBusy(_))
    ));

    fake.set_mode(Mode::PolkitDenied("locked".into()));
    assert!(matches!(
        fake.test_recognition(1000),
        Err(ManagerError::Denied(_))
    ));
}

/// The fake can take its time, so that a caller can be shown not to wait on
/// the thread that called it.
#[test]
fn the_fake_can_take_as_long_as_a_real_test() {
    let fake = fake_with_a_profile();
    fake.set_recognition_delay_ms(80);

    let start = std::time::Instant::now();
    fake.test_recognition(1000).expect("a report");

    assert!(start.elapsed() >= std::time::Duration::from_millis(80));
}
