// SPDX-License-Identifier: GPL-3.0-only
//! The recognition test (issue #51): one verification run for the settings
//! app, answered with how similar the face was.
//!
//! Everywhere else the similarity, the line it has to reach and every
//! liveness detail stay inside the daemon (spec §8.3): a caller that can read
//! the number as often as it likes can tune a presentation attack against
//! it. The owner wants to see how well recognition works on their own
//! machine, so the rule is relaxed for one caller, a connection that has
//! unlocked the manager, and for this much:
//!
//! - whether the face matched, or why there was nothing to compare
//!   ([`TestVerdict`]);
//! - the similarity and the line it had to reach, as whole percentages;
//! - whether the liveness check passed ([`TestLiveness`]), and nothing about
//!   which check or by how much.
//!
//! [`outcome_of`] is where the engine's own account is cut down to that.
//! Nothing else of it leaves this module: no reason string, no gate name, no
//! raw scalar.
//!
//! A test is not an authentication. [`RecognitionTester`] is a different
//! trait from [`LifecycleDispatch`](crate::listener::LifecycleDispatch),
//! which is all the PAM socket's listener holds, so no socket request can
//! ask for one; and the implementation in [`crate::dispatch`] leaves the
//! failure backoff alone.

use std::fmt;

use namtor_proto::pam::{FailureReason, Verdict};

use crate::verify::{failure_of, VerifyDetail};

/// What a test concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestVerdict {
    /// An authentication would have succeeded.
    Match,
    /// A face was seen and an authentication would have failed.
    NoMatch,
    /// No face was found in what the camera saw.
    NoFace,
    /// The user has nothing enrolled to compare with.
    NoProfile,
}

impl TestVerdict {
    /// The word on the wire, and in the audit line.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::NoMatch => "no_match",
            Self::NoFace => "no_face",
            Self::NoProfile => "no_profile",
        }
    }
}

/// Whether the liveness check passed, and no more than that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestLiveness {
    Passed,
    Failed,
    /// The attempt ended before there was anything to check.
    NotChecked,
}

impl TestLiveness {
    /// The word on the wire.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NotChecked => "not_checked",
        }
    }
}

/// Everything a test tells its caller.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RecognitionOutcome {
    pub verdict: TestVerdict,
    /// How similar the face was to the closest enrolled one, 0–100. Zero
    /// whenever no comparison is reported: no face, no profile, a failed
    /// liveness check.
    pub similarity_percent: u32,
    /// The similarity an authentication accepts from, 0–100.
    pub accept_from_percent: u32,
    pub liveness: TestLiveness,
}

/// The numbers are for the caller's screen. `{:?}` leaves them out, so that
/// an outcome that ends up in a log line takes none with it (spec §8.6).
impl fmt::Debug for RecognitionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecognitionOutcome")
            .field("verdict", &self.verdict)
            .field("liveness", &self.liveness)
            .finish_non_exhaustive()
    }
}

/// Why a test could not be run to a verdict. A closed set: the engine's own
/// wording never travels with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecognitionTestError {
    /// Somebody else has the camera: an authentication, an enrollment,
    /// another program. Reported at once; a test never waits its turn.
    CameraBusy,
    /// There is no camera, or it could not be opened.
    NoCamera,
    /// The camera was opened and delivered nothing to look at in time.
    NoFrames,
    /// Anything else that kept the pipeline from reaching a verdict.
    Failed,
}

impl RecognitionTestError {
    /// What the caller is told.
    pub fn detail(self) -> &'static str {
        match self {
            Self::CameraBusy => "the camera is in use",
            Self::NoCamera => "the infrared camera could not be opened",
            Self::NoFrames => "the camera delivered no usable frames",
            Self::Failed => "recognition could not be completed",
        }
    }

    /// The word in the audit line, where a verdict would otherwise stand.
    pub fn as_audit(self) -> &'static str {
        match self {
            Self::CameraBusy => "camera_busy",
            Self::NoCamera => "no_camera",
            Self::NoFrames => "no_frames",
            Self::Failed => "failed",
        }
    }
}

/// The part of the daemon that can run one verification for a test.
///
/// Implemented by the PAM dispatcher, which owns the verify engine, the
/// capture lifecycle and the emitter: a test goes through the engine an
/// authentication goes through, or it would not predict one.
pub trait RecognitionTester: Send + Sync {
    /// Capture once and compare with `target_uid`'s enrolled templates.
    ///
    /// One attempt, bounded like an authentication. The capture is closed
    /// again on every path. Grants nothing and leaves the failure backoff as
    /// it found it.
    fn test_recognition(&self, target_uid: u32)
        -> Result<RecognitionOutcome, RecognitionTestError>;
}

/// A tester that may be gone. The manager service holds the dispatcher this
/// way so that it never keeps the dispatcher alive past its teardown.
impl<T: RecognitionTester> RecognitionTester for std::sync::Weak<T> {
    fn test_recognition(
        &self,
        target_uid: u32,
    ) -> Result<RecognitionOutcome, RecognitionTestError> {
        match self.upgrade() {
            Some(tester) => tester.test_recognition(target_uid),
            None => Err(RecognitionTestError::Failed),
        }
    }
}

/// A similarity as a whole percentage. Out-of-range values are pinned to the
/// ends (z-norm can leave the unit interval), and a NaN becomes 0.
fn percent(value: f32) -> u32 {
    (value * 100.0).round().clamp(0.0, 100.0) as u32
}

/// Cut a verify result down to what a test may tell its caller.
///
/// Like [`failure_of`], this reads the engine's own reason strings, here,
/// inside the process that wrote them, and passes none of them on. A reason
/// it does not know is reported as a plain non-match with no similarity and
/// no liveness claim: rewording the engine can make a test say less, never
/// more.
pub fn outcome_of(detail: &VerifyDetail) -> Result<RecognitionOutcome, RecognitionTestError> {
    let accept_from_percent = percent(detail.threshold);
    let told = |verdict, similarity_percent, liveness| RecognitionOutcome {
        verdict,
        similarity_percent,
        accept_from_percent,
        liveness,
    };
    let outcome = &detail.outcome;
    match outcome.verdict {
        // Matching runs only for a face the liveness check has passed.
        Verdict::Match => Ok(told(
            TestVerdict::Match,
            percent(detail.similarity.unwrap_or(outcome.score)),
            TestLiveness::Passed,
        )),
        Verdict::NoMatch => match outcome.reason.as_deref().unwrap_or("") {
            "no enrollment" | "empty enrollment" => {
                Ok(told(TestVerdict::NoProfile, 0, TestLiveness::NotChecked))
            }
            "no face" => Ok(told(TestVerdict::NoFace, 0, TestLiveness::NotChecked)),
            "below threshold" => {
                // Two values either side of the line can round to the same
                // percentage. A refusal is never shown on the line.
                let shown = detail
                    .similarity
                    .map(percent)
                    .unwrap_or(0)
                    .min(accept_from_percent.saturating_sub(1));
                Ok(told(TestVerdict::NoMatch, shown, TestLiveness::Passed))
            }
            // A presentation-attack veto: the analytic and learned gates,
            // and the cross-sensor check that runs after matching. How close
            // the face came is not said for any of them.
            reason if reason.starts_with("pad veto") || reason.starts_with("fusion:") => {
                Ok(told(TestVerdict::NoMatch, 0, TestLiveness::Failed))
            }
            // The engine's verdict when it never had a frame pair to judge.
            "timeout" => Err(RecognitionTestError::NoFrames),
            _ => Ok(told(TestVerdict::NoMatch, 0, TestLiveness::NotChecked)),
        },
        // The learned model left undecided on every pair: the engine fails
        // closed. To the person testing that is liveness not confirmed, not
        // a fault (#77). A login treats it as before.
        Verdict::Unavailable if outcome.reason.as_deref() == Some("learned pad unavailable") => {
            Ok(told(TestVerdict::NoMatch, 0, TestLiveness::Failed))
        }
        Verdict::Unavailable | Verdict::Refused | Verdict::RateLimited => {
            Err(match failure_of(outcome) {
                Some(FailureReason::CameraBusy) => RecognitionTestError::CameraBusy,
                Some(FailureReason::NoCamera) => RecognitionTestError::NoCamera,
                _ => RecognitionTestError::Failed,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::VerifyOutcome;

    /// The threshold the examples in issue #51 use.
    const LINE: f32 = 0.36;

    fn detail(outcome: VerifyOutcome, similarity: Option<f32>) -> VerifyDetail {
        VerifyDetail {
            outcome,
            similarity,
            threshold: LINE,
        }
    }

    fn told(
        verdict: TestVerdict,
        similarity_percent: u32,
        liveness: TestLiveness,
    ) -> RecognitionOutcome {
        RecognitionOutcome {
            verdict,
            similarity_percent,
            accept_from_percent: 36,
            liveness,
        }
    }

    #[test]
    fn a_match_reports_its_similarity_and_that_liveness_passed() {
        let got = outcome_of(&detail(VerifyOutcome::match_(0.71), Some(0.71)));
        assert_eq!(
            got,
            Ok(told(TestVerdict::Match, 71, TestLiveness::Passed)),
            "matching only runs after the liveness check has passed"
        );
    }

    #[test]
    fn a_face_below_the_line_reports_how_far_below() {
        let got = outcome_of(&detail(
            VerifyOutcome::no_match("below threshold"),
            Some(0.22),
        ));
        assert_eq!(
            got,
            Ok(told(TestVerdict::NoMatch, 22, TestLiveness::Passed))
        );
    }

    /// Every way the liveness check can say no arrives as the same answer:
    /// failed, no similarity, and nothing of the gate or its value.
    #[test]
    fn a_liveness_veto_is_reported_as_failed_and_nothing_else() {
        for reason in [
            "pad veto: energy (0.123)",
            "pad veto: gradient (0.456)",
            "pad veto: specular (0.789)",
            "pad veto: radial (0.012)",
            "pad veto: analytic",
            "pad veto: learned",
        ] {
            let got = outcome_of(&detail(VerifyOutcome::no_match(reason), None));
            assert_eq!(
                got,
                Ok(told(TestVerdict::NoMatch, 0, TestLiveness::Failed)),
                "{reason}"
            );
        }
    }

    /// The learned model left undecided on every pair it was shown: the
    /// engine fails closed with "learned pad unavailable". For the person
    /// testing that is a liveness check that did not pass, not a fault of
    /// the daemon; it was reported as "could not be completed" (#77).
    #[test]
    fn a_learned_model_that_stayed_undecided_is_a_failed_liveness_check() {
        let got = outcome_of(&detail(
            VerifyOutcome::unavailable("learned pad unavailable"),
            None,
        ));
        assert_eq!(got, Ok(told(TestVerdict::NoMatch, 0, TestLiveness::Failed)));
    }

    /// The cross-sensor check is a presentation-attack check too. It runs
    /// after matching, so a similarity exists, and is not passed on: telling
    /// an attacker how close the face was is what the veto is there to avoid.
    #[test]
    fn a_fusion_veto_is_a_liveness_failure_and_keeps_the_similarity_back() {
        for reason in ["fusion: geometric mismatch", "fusion: cross-modal mismatch"] {
            let got = outcome_of(&detail(VerifyOutcome::no_match(reason), Some(0.83)));
            assert_eq!(
                got,
                Ok(told(TestVerdict::NoMatch, 0, TestLiveness::Failed)),
                "{reason}"
            );
        }
    }

    #[test]
    fn no_face_is_its_own_verdict() {
        let got = outcome_of(&detail(VerifyOutcome::no_match("no face"), None));
        assert_eq!(
            got,
            Ok(told(TestVerdict::NoFace, 0, TestLiveness::NotChecked))
        );
    }

    #[test]
    fn nothing_enrolled_is_its_own_verdict() {
        for reason in ["no enrollment", "empty enrollment"] {
            let got = outcome_of(&detail(VerifyOutcome::no_match(reason), None));
            assert_eq!(
                got,
                Ok(told(TestVerdict::NoProfile, 0, TestLiveness::NotChecked)),
                "{reason}"
            );
        }
    }

    /// A reason this module has never heard of must not open anything up.
    #[test]
    fn an_unknown_reason_says_less_not_more() {
        let got = outcome_of(&detail(
            VerifyOutcome::no_match("a gate added next year (0.5)"),
            Some(0.3),
        ));
        assert_eq!(
            got,
            Ok(told(TestVerdict::NoMatch, 0, TestLiveness::NotChecked))
        );
    }

    /// Rounding must not contradict the verdict: a refusal is shown below
    /// the line and an acceptance at or above it.
    #[test]
    fn the_percentages_never_contradict_the_verdict() {
        // 0.3596 rounds to 36, which is the line; it was refused.
        let refused = outcome_of(&detail(
            VerifyOutcome::no_match("below threshold"),
            Some(0.3596),
        ))
        .expect("a verdict");
        assert_eq!(refused.similarity_percent, 35);
        assert_eq!(refused.accept_from_percent, 36);

        // Accepted exactly on the line.
        let accepted =
            outcome_of(&detail(VerifyOutcome::match_(LINE), Some(LINE))).expect("a verdict");
        assert_eq!(accepted.similarity_percent, 36);
        assert_eq!(accepted.accept_from_percent, 36);
    }

    /// Whole percentages between 0 and 100, whatever the engine's scale: a
    /// cosine can be negative, a z-normed score can pass 1.
    #[test]
    fn the_percentages_stay_between_0_and_100() {
        let low = outcome_of(&detail(
            VerifyOutcome::no_match("below threshold"),
            Some(-0.4),
        ))
        .expect("a verdict");
        assert_eq!(low.similarity_percent, 0);

        let high = outcome_of(&VerifyDetail {
            outcome: VerifyOutcome::match_(2.7),
            similarity: Some(2.7),
            threshold: 1.8,
        })
        .expect("a verdict");
        assert_eq!(high.similarity_percent, 100);
        assert_eq!(high.accept_from_percent, 100);

        let nan = outcome_of(&detail(
            VerifyOutcome::no_match("below threshold"),
            Some(f32::NAN),
        ))
        .expect("a verdict");
        assert_eq!(nan.similarity_percent, 0);
    }

    /// The engine's infrastructure failures become one of four fixed
    /// conditions. Which stage failed stays in the daemon.
    #[test]
    fn failures_of_the_pipeline_are_errors_from_a_closed_set() {
        for (reason, expected) in [
            (
                "camera is busy: in use by another program (V4L2 VIDIOC_S_FMT returned EBUSY)",
                RecognitionTestError::CameraBusy,
            ),
            ("no capture source", RecognitionTestError::NoCamera),
            ("differential failed", RecognitionTestError::Failed),
            ("inference failed", RecognitionTestError::Failed),
            ("pad failed", RecognitionTestError::Failed),
            ("learned pad failed", RecognitionTestError::Failed),
            ("store error", RecognitionTestError::Failed),
        ] {
            let got = outcome_of(&detail(VerifyOutcome::unavailable(reason), None));
            assert_eq!(got, Err(expected), "{reason}");
        }
        assert_eq!(
            outcome_of(&detail(VerifyOutcome::refused("remote session"), None)),
            Err(RecognitionTestError::Failed)
        );
    }

    /// The engine's "timeout" means no frame pair was ever evaluated. That
    /// is a camera that showed nothing, not a face that was not there.
    #[test]
    fn an_attempt_that_saw_no_frames_is_an_error_not_a_missing_face() {
        let got = outcome_of(&detail(VerifyOutcome::no_match("timeout"), None));
        assert_eq!(got, Err(RecognitionTestError::NoFrames));
    }

    /// What may be said about a failure is fixed text. None of it may carry
    /// what spec §8.3 keeps in the daemon.
    #[test]
    fn nothing_a_test_says_names_a_gate_or_a_number() {
        let mut said: Vec<&str> = Vec::new();
        for v in [
            TestVerdict::Match,
            TestVerdict::NoMatch,
            TestVerdict::NoFace,
            TestVerdict::NoProfile,
        ] {
            said.push(v.as_wire());
        }
        for l in [
            TestLiveness::Passed,
            TestLiveness::Failed,
            TestLiveness::NotChecked,
        ] {
            said.push(l.as_wire());
        }
        for e in [
            RecognitionTestError::CameraBusy,
            RecognitionTestError::NoCamera,
            RecognitionTestError::NoFrames,
            RecognitionTestError::Failed,
        ] {
            said.push(e.detail());
            said.push(e.as_audit());
        }
        for text in said {
            let lower = text.to_ascii_lowercase();
            for forbidden in [
                "pad",
                "veto",
                "energy",
                "gradient",
                "specular",
                "radial",
                "learned",
                "fusion",
                "score",
                "threshold",
                "embedding",
                "template",
            ] {
                assert!(!lower.contains(forbidden), "{text:?} says {forbidden:?}");
            }
            assert!(
                !text.chars().any(|c| c.is_ascii_digit()),
                "{text:?} carries a number"
            );
        }
    }

    /// The words on the wire are the contract with the client.
    #[test]
    fn the_wire_words_are_fixed() {
        assert_eq!(TestVerdict::Match.as_wire(), "match");
        assert_eq!(TestVerdict::NoMatch.as_wire(), "no_match");
        assert_eq!(TestVerdict::NoFace.as_wire(), "no_face");
        assert_eq!(TestVerdict::NoProfile.as_wire(), "no_profile");
        assert_eq!(TestLiveness::Passed.as_wire(), "passed");
        assert_eq!(TestLiveness::Failed.as_wire(), "failed");
        assert_eq!(TestLiveness::NotChecked.as_wire(), "not_checked");
    }

    /// An outcome that is printed takes no number with it.
    #[test]
    fn an_outcome_does_not_print_its_numbers() {
        let printed = format!("{:?}", told(TestVerdict::Match, 71, TestLiveness::Passed));
        assert!(printed.contains("Match"), "{printed}");
        assert!(!printed.contains("71"), "{printed}");
        assert!(!printed.contains("36"), "{printed}");
    }

    /// A tester held weakly answers like the tester while it is there, and
    /// fails cleanly once it is gone.
    #[test]
    fn a_tester_that_is_gone_fails_instead_of_hanging_on() {
        struct Always;
        impl RecognitionTester for Always {
            fn test_recognition(
                &self,
                _uid: u32,
            ) -> Result<RecognitionOutcome, RecognitionTestError> {
                Ok(RecognitionOutcome {
                    verdict: TestVerdict::NoFace,
                    similarity_percent: 0,
                    accept_from_percent: 36,
                    liveness: TestLiveness::NotChecked,
                })
            }
        }
        let strong = std::sync::Arc::new(Always);
        let weak = std::sync::Arc::downgrade(&strong);
        assert!(weak.test_recognition(1000).is_ok());
        drop(strong);
        assert_eq!(
            weak.test_recognition(1000),
            Err(RecognitionTestError::Failed)
        );
    }
}
