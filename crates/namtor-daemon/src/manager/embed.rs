// SPDX-License-Identifier: GPL-3.0-only
//! Production [`EmbedSource`]: the recognition pipeline behind the enrollment
//! session's "frame → embedding + measurements" seam.
//!
//! [`PipelineEmbedSource`] runs detect → align → embed over a captured frame
//! and then measures that same frame against the detection it produced, so
//! the guidance the user sees is derived from the pixels the embedding was
//! actually computed from. Before this existed there was no production
//! `impl EmbedSource` at all — only test doubles — so `Manager3` enrollment
//! could not capture a single frame.
//!
//! Privacy: frames, crops and embeddings never leave this module's caller.
//! [`EnrollmentCapture`](crate::manager::session::EnrollmentCapture) zeroizes
//! every buffer it holds. What crosses D-Bus is the `GuidanceProgress`
//! projection and, for the session's owner alone, a small
//! [`PreviewFrame`](crate::manager::session::PreviewFrame) of the frame being
//! measured (issue #47).

use namtor_capture::frame::{Frame, PixFmt};
use namtor_recog::pipeline::{PipelineResult, RecognitionPipeline};
use namtor_recog::{quality, FrameMetrics};
use namtor_worker::WorkerError;

use crate::dbus::ApiError;
use crate::manager::session::EmbedSource;

/// The detect → align → embed step, abstracted so [`PipelineEmbedSource`] can
/// be tested without ONNX weights on disk.
///
/// The one production implementor is [`RecognitionPipeline`]; the signature is
/// deliberately identical to
/// [`RecognitionPipeline::process_frame`] so the impl is a straight forward.
pub trait FramePipeline: Send {
    fn process_frame(
        &mut self,
        frame: &[u8],
        w: u32,
        h: u32,
    ) -> Result<Option<PipelineResult>, WorkerError>;
}

impl FramePipeline for RecognitionPipeline {
    fn process_frame(
        &mut self,
        frame: &[u8],
        w: u32,
        h: u32,
    ) -> Result<Option<PipelineResult>, WorkerError> {
        RecognitionPipeline::process_frame(self, frame, w, h)
    }
}

/// Rates a frame's sharpness against the sharp frames of its own session.
///
/// [`quality::measure`] puts sharpness on a fixed scale, and sensors do not
/// share one: a still, in-focus face on the reference IR camera reaches
/// about a tenth of what that scale calls sharp, so every frame of every scan
/// was advised to "hold still" (issue #44). What can be told without knowing
/// the sensor is whether a frame is softer than its neighbours — which is
/// also the only thing that advice can help with.
///
/// The level is what the session's frames measure when nothing is wrong
/// with them. A sharper frame raises it a little. A softer one lowers it
/// according to whether it stands alone:
///
/// - a frame softer than the level and unlike the frame before it is taken
///   for what the gauge is there to find, a smeared one, and hardly moves
///   the level, so that it rates low against it;
/// - a frame softer than the level and like the frame before it is taken
///   for how the session's frames are now, and the level goes half the way
///   to it.
///
/// So one smeared frame stands out, and a change that lasts — the person sat
/// back, exposure settled, a run of frames that measured far too sharp is
/// over — is followed within a handful of frames. It used to sink a
/// hundredth of the way per frame whatever the frame, and six frames that
/// measured four times as sharp (a glint, noise in a dark frame) left
/// ordinary ones rated under a half for some five seconds and short of 0.9
/// for half a minute (issue #61).
///
/// Its limit, by construction: frames that stay softer and alike are the
/// session's own after about a second, whether the person sat back or went
/// on moving, and a session that is smeared throughout rates as sharp.
#[derive(Debug, Default)]
struct SharpnessGauge {
    /// What a sharp frame of this session measures, on `measure`'s scale.
    level: f32,
    /// What the frame before this one measured.
    previous: f32,
}

impl SharpnessGauge {
    /// Share of the gap closed by a frame sharper than the level.
    const RISE: f32 = 0.10;
    /// Share of the gap closed by a frame softer than the level that the
    /// frame before it bears out. At a half, ordinary frames rate above 0.9
    /// again from the sixth after a run four times as sharp: within the
    /// second (7–8 frames on the reference camera) the wizard's guidance
    /// should take to come right.
    const FALL_BORNE_OUT: f32 = 0.50;
    /// Share of the gap closed by one that stands alone. Small enough that
    /// a frame a quarter as sharp as its neighbours rates under 0.3, where
    /// the guidance says "hold still".
    const FALL_ALONE: f32 = 0.05;
    /// Two frames are alike when the softer measures at least this share of
    /// the sharper. The reference camera's ordinary frames lie within about
    /// a fifth of one another (0.10–0.12 around a median of 0.11).
    const ALIKE: f32 = 0.75;

    /// `measured` on [`quality::measure`]'s fixed scale in, `0.0..=1.0`
    /// relative to the session's sharp frames out. A frame with no texture
    /// at all rates 0.
    fn rate(&mut self, measured: f32) -> f32 {
        if !measured.is_finite() || measured <= 0.0 {
            return 0.0;
        }
        if self.level <= 0.0 {
            self.level = measured;
            self.previous = measured;
        }
        let alike = measured.min(self.previous) >= Self::ALIKE * measured.max(self.previous);
        let step = if measured > self.level {
            Self::RISE
        } else if alike {
            Self::FALL_BORNE_OUT
        } else {
            Self::FALL_ALONE
        };
        self.level += step * (measured - self.level);
        self.previous = measured;
        (measured / self.level).clamp(0.0, 1.0)
    }
}

/// [`EmbedSource`] backed by a real recognition pipeline.
///
/// One per enrollment session: it carries what the session has learnt about
/// its sensor ([`SharpnessGauge`]).
pub struct PipelineEmbedSource<P: FramePipeline> {
    pipeline: P,
    sharpness: SharpnessGauge,
}

impl<P: FramePipeline> PipelineEmbedSource<P> {
    pub fn new(pipeline: P) -> Self {
        Self {
            pipeline,
            sharpness: SharpnessGauge::default(),
        }
    }
}

impl PipelineEmbedSource<RecognitionPipeline> {
    /// Load the YuNet + SFace weights and wrap them. The 640×640 detector
    /// input matches the auth path (`VerifyEngine::new`), so enrollment and
    /// verification see the same detector geometry.
    pub fn load(
        yunet_path: &std::path::Path,
        sface_path: &std::path::Path,
    ) -> Result<Self, ApiError> {
        let pipeline = RecognitionPipeline::new(yunet_path, sface_path, (640, 640))
            .map_err(|e| ApiError::State(format!("recognition pipeline load: {e}")))?;
        Ok(Self::new(pipeline))
    }
}

impl<P: FramePipeline> EmbedSource for PipelineEmbedSource<P> {
    fn embed(&mut self, frame: &Frame) -> Result<Option<(Vec<f32>, FrameMetrics)>, ApiError> {
        // The detector reads the buffer as tightly packed 8-bit greyscale.
        // Handing it anything else would not fail loudly — it would detect
        // faces in reinterpreted chroma — so the format is checked, not
        // assumed.
        if frame.format != PixFmt::Grey8 {
            return Err(ApiError::State(format!(
                "enrollment needs a greyscale frame, got {:?}",
                frame.format
            )));
        }
        let needed = (frame.width as usize).saturating_mul(frame.height as usize);
        if needed == 0 || frame.data.len() < needed {
            return Err(ApiError::State(format!(
                "frame buffer holds {} samples, geometry declares {needed}",
                frame.data.len()
            )));
        }
        let result = self
            .pipeline
            .process_frame(&frame.data, frame.width, frame.height)
            .map_err(|e| ApiError::State(format!("recognition pipeline: {e}")))?;
        // `Ok(None)` is the "no face detected" path, which the session counts
        // as `rejected_no_face` rather than dropping silently.
        let Some(PipelineResult {
            detection,
            embedding,
        }) = result
        else {
            return Ok(None);
        };
        let mut metrics = quality::measure(&frame.data, frame.width, frame.height, &detection);
        metrics.blur = self.sharpness.rate(metrics.blur);
        Ok(Some((embedding.vector, metrics)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_capture::frame::{EmitterState, Frame, PixFmt};
    use namtor_recog::detect::{Detection, FaceBox, Landmarks};
    use namtor_recog::embed::Embedding;
    use namtor_recog::pipeline::PipelineResult;
    use namtor_worker::WorkerError;
    use std::time::Duration;

    fn grey_frame(w: u32, h: u32, fill: u8) -> Frame {
        Frame {
            data: vec![fill; (w * h) as usize],
            format: PixFmt::Grey8,
            width: w,
            height: h,
            ts_mono: Duration::from_millis(0),
            sof: None,
            emitter: EmitterState::On,
            quality: None,
        }
    }

    fn centered_detection(w: u32, h: u32) -> Detection {
        let (bw, bh) = (w as f32 * 0.4, h as f32 * 0.5);
        let (x, y) = ((w as f32 - bw) * 0.5, (h as f32 - bh) * 0.5);
        let eye_y = y + bh * 0.35;
        Detection {
            box_: FaceBox {
                x,
                y,
                w: bw,
                h: bh,
                score: 0.93,
            },
            landmarks: Landmarks {
                right_eye: (x + bw * 0.3, eye_y),
                left_eye: (x + bw * 0.7, eye_y),
                nose: (x + bw * 0.5, y + bh * 0.55),
                right_mouth: (x + bw * 0.35, y + bh * 0.75),
                left_mouth: (x + bw * 0.65, y + bh * 0.75),
            },
        }
    }

    /// Pipeline stub: no ONNX weights, no camera.
    enum StubPipeline {
        Nothing,
        Detects(Detection),
        Fails,
    }

    impl FramePipeline for StubPipeline {
        fn process_frame(
            &mut self,
            _frame: &[u8],
            _w: u32,
            _h: u32,
        ) -> Result<Option<PipelineResult>, WorkerError> {
            match self {
                Self::Nothing => Ok(None),
                Self::Detects(d) => Ok(Some(PipelineResult {
                    detection: d.clone(),
                    embedding: Embedding {
                        vector: vec![0.1; 128],
                    },
                })),
                Self::Fails => Err(WorkerError::Infer("inference exploded".into())),
            }
        }
    }

    #[test]
    fn pipeline_embed_source_returns_none_when_no_face_detected() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Nothing);
        let frame = grey_frame(640, 360, 130);
        assert!(src.embed(&frame).expect("embed").is_none());
    }

    #[test]
    fn pipeline_embed_source_returns_embedding_and_metrics_on_detection() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Detects(centered_detection(640, 360)));
        let frame = grey_frame(640, 360, 130);
        let (embedding, metrics) = src.embed(&frame).expect("embed").expect("detection");
        assert_eq!(embedding.len(), 128);
        assert!(metrics.detection_confidence > 0.0);
        // The metrics must describe THIS frame, not a constant: a uniform
        // mid-grey fill is perfectly exposed and perfectly unsharp.
        assert!(metrics.illumination > 0.9, "metrics {metrics:?}");
        assert_eq!(metrics.blur, 0.0, "metrics {metrics:?}");
        assert!(metrics.landmark_spread > 0.0, "metrics {metrics:?}");
        assert!(metrics.face_fraction > 0.0, "metrics {metrics:?}");
    }

    /// A fine checkerboard of `amplitude` around mid-grey. The Laplacian's
    /// spread — the raw sharpness — is proportional to the amplitude: 1 gives
    /// about what a still, in-focus face gives on the reference IR camera.
    fn textured_frame(w: u32, h: u32, amplitude: u8) -> Frame {
        let mut frame = grey_frame(w, h, 130);
        for y in 0..h {
            for x in 0..w {
                frame.data[(y * w + x) as usize] = if (x + y) % 2 == 0 {
                    130 + amplitude
                } else {
                    130 - amplitude
                };
            }
        }
        frame
    }

    fn sharpness_of(src: &mut PipelineEmbedSource<StubPipeline>, frame: &Frame) -> f32 {
        src.embed(frame).expect("embed").expect("detection").1.blur
    }

    /// Issue #44, measured live: a still, in-focus face on the reference
    /// camera rates about 0.11 on the fixed sharpness scale, where "hold
    /// still" starts below 0.30. So the wizard said "Needs attention:
    /// Steadiness" for the whole of a scan in which nothing moved. Sharpness
    /// is rated against the session's own frames instead: what this sensor
    /// delivers when the person is still is what sharp means here.
    #[test]
    fn a_soft_sensors_ordinary_frame_is_not_called_unsteady() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Detects(centered_detection(640, 360)));
        let frame = textured_frame(640, 360, 1);

        let mut last = 0.0;
        for _ in 0..5 {
            last = sharpness_of(&mut src, &frame);
        }
        assert!(last >= 0.9, "an ordinary frame of this sensor rated {last}");
    }

    /// What the rating is for: a frame much less sharp than the ones around
    /// it stands out, and a sharp one after it rates as sharp again.
    #[test]
    fn a_frame_much_softer_than_the_sessions_own_is_called_out() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Detects(centered_detection(640, 360)));
        let sharp = textured_frame(640, 360, 4);
        let smeared = textured_frame(640, 360, 1);
        for _ in 0..10 {
            sharpness_of(&mut src, &sharp);
        }

        let rated = sharpness_of(&mut src, &smeared);
        assert!(
            rated < 0.3,
            "a quarter of the session's sharpness rated {rated}"
        );

        let again = sharpness_of(&mut src, &sharp);
        assert!(
            again >= 0.9,
            "one soft frame must not drag the scale down: {again}"
        );
    }

    /// What an ordinary frame of the reference camera measures on
    /// `quality::measure`'s scale (issue #44: 0.10–0.19, median 0.11).
    const ORDINARY: f32 = 0.11;

    fn settled_gauge() -> SharpnessGauge {
        let mut gauge = SharpnessGauge::default();
        for _ in 0..20 {
            gauge.rate(ORDINARY);
        }
        gauge
    }

    /// Issue #61, one direction: the level rose a tenth of the way to a
    /// sharper frame and sank a hundredth of the way to a softer one. Six
    /// frames four times as sharp — a glint, noise in a dark frame, a hand
    /// in the picture — so left the session's ordinary frames rated under a
    /// half for some five seconds, and short of 0.9 for half a minute. They
    /// must rate as sharp again within about a second of frames: seven or
    /// eight at the camera's measured 7.5 per second.
    #[test]
    fn ordinary_frames_rate_as_sharp_again_a_second_after_a_run_of_sharper_ones() {
        let mut gauge = settled_gauge();
        for _ in 0..6 {
            gauge.rate(4.0 * ORDINARY);
        }
        let after: Vec<f32> = (0..8).map(|_| gauge.rate(ORDINARY)).collect();
        assert!(
            after[6] >= 0.9 && after[7] >= 0.9,
            "the seventh and eighth ordinary frame must rate as sharp: {after:?}"
        );
        assert!(
            after.windows(2).all(|pair| pair[1] >= pair[0]),
            "and the way back is steady: {after:?}"
        );
    }

    /// The same after a run long enough for the level to have arrived at
    /// the sharper frames altogether.
    #[test]
    fn a_long_run_of_sharper_frames_is_left_behind_as_fast() {
        let mut gauge = settled_gauge();
        for _ in 0..60 {
            gauge.rate(4.0 * ORDINARY);
        }
        let after: Vec<f32> = (0..8).map(|_| gauge.rate(ORDINARY)).collect();
        assert!(after[7] >= 0.9, "{after:?}");
    }

    /// The other direction, which the faster way down must not cost: one
    /// frame a quarter as sharp as its neighbours is called out, and the
    /// frame after it is not.
    #[test]
    fn a_lone_soft_frame_is_still_called_out() {
        let mut gauge = settled_gauge();
        let soft = gauge.rate(ORDINARY / 4.0);
        assert!(soft < 0.3, "a quarter as sharp rated {soft}");
        let next = gauge.rate(ORDINARY);
        assert!(next >= 0.9, "the frame after it rated {next}");

        // Also straight after the gauge has come back from a sharper run.
        for _ in 0..6 {
            gauge.rate(4.0 * ORDINARY);
        }
        for _ in 0..8 {
            gauge.rate(ORDINARY);
        }
        let soft = gauge.rate(ORDINARY / 4.0);
        assert!(soft < 0.3, "after a recovery it rated {soft}");
    }

    /// Real frames are not alike: the camera's ordinary ones spread over
    /// about a fifth of their value. Neither that spread nor one much
    /// sharper frame among them may blunt the gauge for a soft one.
    #[test]
    fn a_soft_frame_is_called_out_among_frames_that_vary() {
        let ordinary = [0.100, 0.120, 0.110, 0.105, 0.115, 0.110, 0.100, 0.120];
        let mut gauge = SharpnessGauge::default();
        let mut rated = Vec::new();
        for _ in 0..4 {
            for measured in ordinary {
                rated.push(gauge.rate(measured));
            }
        }
        assert!(
            rated[8..].iter().all(|r| *r >= 0.8),
            "ordinary frames that vary rate as sharp: {rated:?}"
        );
        let soft = gauge.rate(ORDINARY / 4.0);
        assert!(soft < 0.3, "rated {soft}");

        gauge.rate(0.110);
        gauge.rate(0.190);
        let after_a_sharp_one = gauge.rate(0.110);
        assert!(after_a_sharp_one >= 0.8, "rated {after_a_sharp_one}");
        let soft = gauge.rate(ORDINARY / 4.0);
        assert!(soft < 0.3, "rated {soft}");
    }

    /// The price of following a change within a second, stated: frames that
    /// stay softer, and alike, are the session's own after about a second.
    /// (The gauge cannot tell a person who went on moving from one who sat
    /// back, and the second must not be told to hold still for ever.)
    #[test]
    fn frames_that_stay_softer_become_the_sessions_own() {
        let mut gauge = settled_gauge();
        let rated: Vec<f32> = (0..8).map(|_| gauge.rate(ORDINARY / 2.0)).collect();
        assert!(rated[0] < 0.6, "the first is rated against the old level");
        assert!(rated[7] >= 0.9, "{rated:?}");
    }

    #[test]
    fn pipeline_embed_source_reports_inference_failure_as_an_error() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Fails);
        let frame = grey_frame(640, 360, 130);
        assert!(src.embed(&frame).is_err());
    }

    #[test]
    fn pipeline_embed_source_rejects_a_non_greyscale_frame() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Detects(centered_detection(64, 64)));
        let mut frame = grey_frame(64, 64, 130);
        frame.format = PixFmt::Yuyv;
        frame.data = vec![130; 64 * 64 * 2];
        assert!(
            src.embed(&frame).is_err(),
            "a YUYV buffer must not be fed to a greyscale detector"
        );
    }

    #[test]
    fn pipeline_embed_source_rejects_a_frame_shorter_than_its_geometry() {
        let mut src = PipelineEmbedSource::new(StubPipeline::Detects(centered_detection(64, 64)));
        let mut frame = grey_frame(64, 64, 130);
        frame.data.truncate(100);
        assert!(src.embed(&frame).is_err());
    }
}
