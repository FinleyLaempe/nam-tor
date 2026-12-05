// SPDX-License-Identifier: GPL-3.0-only
//! The recognition test against the shipped verify engine (issue #51).
//!
//! The unit tests give the dispatcher an engine that answers what it is told
//! to. This builds the real [`VerifyEngine`], with the real detector and
//! embedder, and checks the two things only it can show: that
//! `verify_detailed` and `verify` are one verification, and that what the
//! engine reports when there is nobody to compare, or nobody in the picture,
//! comes out of [`outcome_of`] as the verdict the settings app shows.
//!
//! No camera is opened and nothing under `/var/lib/namtor` is touched: the
//! frames are synthetic and the store is a temporary directory. What this
//! cannot show is a face: a similarity being recorded, a match and a
//! liveness veto need a real person in front of a real camera, and the
//! repository holds no picture of one.
//!
//! Needs the ONNX weights. Without them every test here says so and returns.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use namtor_capture::frame::{EmitterState, Frame, PixFmt};
use namtor_capture::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};
use namtor_daemon::recognition_test::{
    outcome_of, RecognitionTestError, TestLiveness, TestVerdict,
};
use namtor_daemon::verify::{VerifyEngine, DEFAULT_MATCH_THRESHOLD};
use namtor_proto::pam::Verdict;
use namtor_store::{EnrollmentMeta, Template, TemplateRecord, TemplateStore};

const UID: u32 = 4242;
const W: u32 = 640;
const H: u32 = 360;

/// The detector and embedder weights, or `None` (said once) when this
/// checkout has none. `NAMTOR_MODELS_DIR` wins, as for the daemon; otherwise
/// the repo-relative directory a developer checkout keeps them in.
fn weights() -> Option<(PathBuf, PathBuf)> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("NAMTOR_MODELS_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../var/lib/namtor/models"));
    for dir in &dirs {
        let yunet = dir.join("yunet_2023mar.onnx");
        let sface = dir.join("sface_2021dec.onnx");
        if yunet.is_file() && sface.is_file() {
            return Some((yunet, sface));
        }
    }
    eprintln!(
        "skip: no ONNX weights (yunet_2023mar.onnx, sface_2021dec.onnx) in {dirs:?}. \
         Set NAMTOR_MODELS_DIR to run this."
    );
    None
}

/// An engine over a store in `dir`, with `templates` enrolled for [`UID`]
/// when there are any.
fn engine(
    weights: &(PathBuf, PathBuf),
    dir: &tempfile::TempDir,
    templates: Vec<Template>,
) -> VerifyEngine {
    let key_path = dir.path().join("key");
    let selector = || {
        namtor_store::crypto::BackendSelector::file()
            .with_root_secret_path(dir.path().join("root_secret"))
    };
    if !templates.is_empty() {
        let store = TemplateStore::open_with_selector(dir.path(), &key_path, &mut selector())
            .expect("open the temporary store");
        store
            .store(&TemplateRecord {
                meta: EnrollmentMeta {
                    uid: UID,
                    username: "recognition-test".into(),
                    model_id: "sface_2021dec".into(),
                    model_quant: namtor_proto::worker::Quant::Fp32,
                    created_at_us: 0,
                    num_templates: templates.len() as u32,
                    znorm_mean: None,
                    znorm_std: None,
                    extrinsics: None,
                },
                templates,
            })
            .expect("store the templates");
    }
    VerifyEngine::new_with_selector(
        &weights.0,
        &weights.1,
        dir.path(),
        &key_path,
        &mut selector(),
    )
    .expect("build the verify engine")
}

/// One enrolled template. What it looks like does not matter here: nothing
/// in these tests gets as far as being compared with it.
fn a_template() -> Vec<Template> {
    let mut vector = vec![0.0f32; 128];
    vector[0] = 1.0;
    vec![Template {
        vector,
        quality: 1.0,
        is_anchor: true,
    }]
}

/// `frames` flat grey frames with nobody in them, then the end of the
/// stream. Untagged, so each one is judged as a pair of its own.
struct EmptyRoom {
    frames: usize,
}

impl CaptureSource for EmptyRoom {
    fn caps(&self) -> SourceCaps {
        SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: W,
            height: H,
            fps: 30,
            has_metadata: false,
        }
    }
    fn start(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
        if self.frames == 0 {
            return Ok(None);
        }
        self.frames -= 1;
        Ok(Some(Frame {
            data: vec![96; (W * H) as usize],
            format: PixFmt::Grey8,
            width: W,
            height: H,
            ts_mono: Duration::ZERO,
            sof: None,
            emitter: EmitterState::Unknown,
            quality: None,
        }))
    }
    fn stop(&mut self) {}
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Nobody enrolled: the engine says so before it looks at a frame, and the
/// test's caller is told there is no profile, with the line a login accepts
/// from and no similarity.
#[test]
fn nothing_enrolled_is_reported_as_no_profile() {
    let Some(weights) = weights() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = engine(&weights, &dir, Vec::new());

    let detail = engine.verify_detailed(&mut EmptyRoom { frames: 3 }, UID, soon());

    assert_eq!(detail.outcome.verdict, Verdict::NoMatch);
    assert_eq!(detail.similarity, None, "nothing was compared");
    assert_eq!(detail.threshold, DEFAULT_MATCH_THRESHOLD);
    let told = outcome_of(&detail).expect("a verdict");
    assert_eq!(told.verdict, TestVerdict::NoProfile);
    assert_eq!(told.liveness, TestLiveness::NotChecked);
    assert_eq!(told.similarity_percent, 0);
    assert_eq!(
        told.accept_from_percent, 45,
        "the engine's own threshold, as a percentage"
    );
}

/// Somebody enrolled and nobody in the picture: the real detector finds no
/// face, and that reaches the caller as "no face", not as a non-match with a
/// similarity of zero.
#[test]
fn an_empty_picture_is_reported_as_no_face() {
    let Some(weights) = weights() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = engine(&weights, &dir, a_template());

    let detail = engine.verify_detailed(&mut EmptyRoom { frames: 3 }, UID, soon());

    assert_eq!(detail.outcome.verdict, Verdict::NoMatch);
    assert_eq!(detail.similarity, None, "matching never ran");
    let told = outcome_of(&detail).expect("a verdict");
    assert_eq!(told.verdict, TestVerdict::NoFace);
    assert_eq!(told.liveness, TestLiveness::NotChecked);
    assert_eq!(told.similarity_percent, 0);
}

/// A capture that delivers nothing is a camera problem, and is not dressed
/// up as a verdict about a face.
#[test]
fn a_capture_with_no_frames_is_an_error() {
    let Some(weights) = weights() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut engine = engine(&weights, &dir, a_template());

    let detail = engine.verify_detailed(&mut EmptyRoom { frames: 0 }, UID, soon());

    assert_eq!(outcome_of(&detail), Err(RecognitionTestError::NoFrames));
}

/// The point of `verify_detailed`: it is the verification an authentication
/// runs, not a second one. On the same input `verify` returns the outcome
/// the detail carries, and a non-match still leaves the engine with a score
/// of zero, which is what the PAM reply is built from.
#[test]
fn the_detailed_verification_is_the_one_authentication_runs() {
    let Some(weights) = weights() else {
        return;
    };
    for (templates, frames) in [(Vec::new(), 3), (a_template(), 3), (a_template(), 0)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut engine = engine(&weights, &dir, templates);

        let plain = engine.verify(&mut EmptyRoom { frames }, UID, soon());
        let detail = engine.verify_detailed(&mut EmptyRoom { frames }, UID, soon());

        assert_eq!(plain.verdict, detail.outcome.verdict);
        assert_eq!(plain.reason, detail.outcome.reason);
        assert_eq!(plain.score, detail.outcome.score);
        assert_eq!(plain.score, 0.0, "a non-match carries no score");
    }
}
