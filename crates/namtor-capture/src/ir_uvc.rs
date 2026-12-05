// SPDX-License-Identifier: GPL-3.0-only
//! `IrUvc` capture source: V4L2 MMAP streaming for the IR sensor, with
//! optional metadata-node pairing and emitter-state tagging by frame parity.
//!
//! Spec §4.4: on MSXU-mode devices the firmware pairs frames (strict 1:1
//! alternation), so emitter state is frame parity — even = On, odd = Off. On
//! vendor-XU devices the userspace strobe tags via `strobe::classify`, but
//! that lives in `namtor-uvc`; here we accept an `EmitterPolicy` so the
//! caller selects the tagging strategy without this crate depending on
//! `namtor-uvc` (which already depends on `namtor-capture` for `Frame`).

use std::path::Path;
use std::time::Duration;

use crate::frame::{EmitterState, Frame, PixFmt};
use crate::source::{CaptureError, CaptureSource, SourceCaps};
use crate::v4l2::{V4l2Format, V4l2Stream, V4L2_PIX_FMT_GREY};

/// A raw frame from the streaming layer: owned bytes, kernel timestamp,
/// optional USB SOF counter, and a monotonic frame index for parity.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub data: Vec<u8>,
    pub ts: Duration,
    pub sof: Option<u16>,
    pub frame_index: u64,
}

/// Abstracts the streaming layer so `IrUvc` is unit-testable without a device.
pub trait Streamer: Send {
    /// Frames the device produced that this streamer never dequeued, summed
    /// over the stream. Default `0` for mock streamers, which cannot drop.
    fn dropped_frames(&self) -> u64 {
        0
    }

    /// First step of a start: takes the camera without letting it stream.
    /// Sets the format where that is due, requests `buffer_count` MMAP
    /// buffers and queues them.
    ///
    /// Everything a driver refuses because somebody else holds the camera
    /// (EBUSY) is asked for here, and nothing here makes the device deliver
    /// a frame. A caller with something to do to the device before its
    /// first frame, and only if the camera is really its own, does it
    /// between this and [`Self::stream_on`]: the daemon lights the emitter
    /// there (issue #59). A take that fails leaves nothing taken.
    ///
    /// Default is a no-op, for mock streamers and for a streamer that does
    /// everything in [`Self::start`].
    fn take(&mut self, buffer_count: u32) -> Result<(), CaptureError> {
        let _ = buffer_count;
        Ok(())
    }

    /// Second step: starts the stream [`Self::take`] prepared. From here on
    /// frames arrive. A stream that will not start gives back what the take
    /// took.
    ///
    /// The default is the whole of [`Self::start`], so that a streamer
    /// written with `start` alone still starts under a caller that takes
    /// first; `buffer_count` is for that.
    fn stream_on(&mut self, buffer_count: u32) -> Result<(), CaptureError> {
        self.start(buffer_count)
    }

    /// Both steps in one: requests and queues `buffer_count` MMAP buffers
    /// and starts streaming. Default is a no-op for mock streamers. A
    /// streamer that implements the two steps implements this as the two
    /// of them.
    fn start(&mut self, buffer_count: u32) -> Result<(), CaptureError> {
        let _ = buffer_count;
        Ok(())
    }

    /// Stops streaming and releases buffers, so that a stopped streamer
    /// does not keep the camera from anybody else; [`Self::take`] takes it
    /// up again. Default is a no-op.
    fn stop(&mut self) {}

    fn next_raw(&mut self) -> Result<RawFrame, CaptureError>;
}

/// Tags each frame's emitter state. `Parity` for MSXU-mode firmware strobing;
/// `Constant(Unknown)` when the caller has not classified the strobe yet.
pub trait EmitterPolicy: Send {
    fn tag(&self, frame_index: u64) -> EmitterState;
}

/// MSXU-mode parity: even frames are illuminated, odd frames are dark.
pub struct ParityPolicy;

impl EmitterPolicy for ParityPolicy {
    fn tag(&self, frame_index: u64) -> EmitterState {
        if frame_index.is_multiple_of(2) {
            EmitterState::On
        } else {
            EmitterState::Off
        }
    }
}

/// No strobe information yet — the pipeline has not classified the device.
pub struct UnknownPolicy;

impl EmitterPolicy for UnknownPolicy {
    fn tag(&self, _frame_index: u64) -> EmitterState {
        EmitterState::Unknown
    }
}

/// IR UVC capture source, generic over the streaming layer and the emitter
/// tagging policy.
pub struct IrUvc<S: Streamer, P: EmitterPolicy> {
    streamer: S,
    policy: P,
    caps: SourceCaps,
    /// The camera is this source's: [`Self::take`] has succeeded and
    /// nothing has given it up since.
    taken: bool,
    started: bool,
    width: u32,
    height: u32,
}

/// MMAP buffers a source streams with: the depth of its ring.
const RING_BUFFERS: u32 = 4;

impl<S: Streamer, P: EmitterPolicy> IrUvc<S, P> {
    pub fn new(streamer: S, policy: P, caps: SourceCaps) -> Self {
        let width = caps.width;
        let height = caps.height;
        Self {
            streamer,
            policy,
            caps,
            taken: false,
            started: false,
            width,
            height,
        }
    }

    /// First step of [`CaptureSource::start`]: take the camera, without
    /// letting it stream ([`Streamer::take`]). Fails as
    /// [`CaptureError::Busy`] when somebody else holds it; no frame is
    /// delivered before [`Self::stream_on`].
    pub fn take(&mut self) -> Result<(), CaptureError> {
        self.taken = false;
        self.started = false;
        self.streamer.take(RING_BUFFERS)?;
        self.taken = true;
        Ok(())
    }

    /// Second step: let the camera stream ([`Streamer::stream_on`]), taking
    /// it first if that was not done. A stream that will not start leaves
    /// the source not started and the camera given up.
    pub fn stream_on(&mut self) -> Result<(), CaptureError> {
        if !self.taken {
            self.take()?;
        }
        let streaming = self.streamer.stream_on(RING_BUFFERS);
        self.taken = streaming.is_ok();
        self.started = streaming.is_ok();
        streaming
    }

    fn build_frame(&mut self, raw: RawFrame) -> Frame {
        Frame {
            data: raw.data,
            format: PixFmt::Grey8,
            width: self.width,
            height: self.height,
            ts_mono: raw.ts,
            sof: raw.sof,
            emitter: self.policy.tag(raw.frame_index),
            quality: None,
        }
    }
}

impl<S: Streamer, P: EmitterPolicy> CaptureSource for IrUvc<S, P> {
    fn caps(&self) -> SourceCaps {
        self.caps
    }

    fn dropped_frames(&self) -> u64 {
        self.streamer.dropped_frames()
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        self.take()?;
        self.stream_on()
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
        if !self.started {
            return Err(CaptureError::NotStarted);
        }
        let raw = self.streamer.next_raw()?;
        Ok(Some(self.build_frame(raw)))
    }

    fn stop(&mut self) {
        self.streamer.stop();
        self.taken = false;
        self.started = false;
    }
}

/// Tracks the strobe phase of a V4L2 stream across dropped frames.
///
/// [`ParityPolicy`] reads emitter-on/emitter-off off the parity of the frame
/// index. A counter incremented once per dequeue assumes the consumer never
/// misses a frame; enrollment spends ~100 ms of ONNX per frame against a
/// sensor producing one every 33 ms, so the ring overruns and the driver
/// drops frames continuously. After a gap of odd length the label inverted
/// for the rest of the stream: every illuminated frame recorded as dark and
/// every dark one as illuminated.
///
/// Neither shipped consumer was harmed by that, and the reason is worth
/// stating so nobody relaxes it by accident. `VerifyEngine` pairs frames by
/// label, and an inverted label still alternates, so pairs still form; it
/// then calls `illuminated_first`, which reorders the pair by measured mean
/// brightness and discards the label. Enrollment's `PipelineEmbedSource`
/// ignores the label entirely and embeds every frame. So the label was
/// wrong, and nothing downstream currently depends on it being right —
/// which is exactly the state in which a later reader trusts it.
///
/// The driver's `sequence` counts frames it produced whether or not they
/// were dequeued, so stepping by its delta keeps the phase on the sensor. A
/// driver that reports no sequence leaves it pinned at 0; the delta floors
/// at 1 and the behaviour is the old one exactly.
#[derive(Debug, Default)]
struct PhaseTracker {
    index: u64,
    last: Option<u32>,
    dropped: u64,
}

impl PhaseTracker {
    /// Record a dequeued frame with driver sequence `sequence` and return
    /// the strobe phase index to label it with.
    fn observe(&mut self, sequence: u32) -> u64 {
        let step = match self.last {
            None => 0,
            // `wrapping_sub` because the driver's counter is u32 and wraps.
            // Flooring at 1 covers a driver that never moves it.
            Some(prev) => u64::from(sequence.wrapping_sub(prev)).max(1),
        };
        self.dropped += step.saturating_sub(1);
        self.last = Some(sequence);
        self.index += step;
        self.index
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The stream was stopped and is being started again. The driver counts
    /// the new one from wherever it likes, usually 0, so the next sequence
    /// is not compared with the last of the stream before. What was lost so
    /// far stays counted.
    fn restart(&mut self) {
        self.last = None;
    }
}

/// Production streaming layer: V4L2 MMAP on the IR node, with an optional
/// second V4L2 stream on the metadata node for SOF extraction.
pub struct V4l2IrStream {
    ir: V4l2Stream,
    meta: Option<V4l2Stream>,
    phase: PhaseTracker,
    /// Width and height `open` asked the IR node for.
    requested: (u32, u32),
    /// The camera was given up since the format was last set (see
    /// [`Self::give_up`]), so the next start sets it again.
    given_up: bool,
    #[allow(dead_code)]
    format: V4l2Format,
}

impl V4l2IrStream {
    /// Opens the IR node and negotiates GREY format. If `metadata_node` is
    /// given, opens it too for per-frame SOF pairing.
    pub fn open(
        ir_node: &Path,
        metadata_node: Option<&Path>,
        width: u32,
        height: u32,
    ) -> Result<Self, CaptureError> {
        let mut ir = V4l2Stream::open(ir_node).map_err(v4l2_err_to_capture)?;
        let format = ir
            .negotiate_format(width, height, V4L2_PIX_FMT_GREY)
            .map_err(v4l2_err_to_capture)?;

        let meta = match metadata_node {
            Some(p) => {
                let m = V4l2Stream::open_meta(p).map_err(v4l2_err_to_capture)?;
                Some(m)
            }
            None => None,
        };

        Ok(Self {
            ir,
            meta,
            phase: PhaseTracker::default(),
            requested: (width, height),
            given_up: false,
            format,
        })
    }

    /// Requests and mmap's `count` buffers on both streams, queues them, and
    /// starts streaming. Must be called before `next_raw`. The two steps of
    /// it are [`Self::take_buffers`] and [`Self::begin_streaming`].
    ///
    /// Also the way back from [`Streamer::stop`].
    pub fn start_streaming(&mut self, count: u32) -> Result<(), CaptureError> {
        self.take_buffers(count)?;
        self.begin_streaming()
    }

    /// Takes the camera without starting it: sets the format again if the
    /// camera was given up since, then requests, maps and queues `count`
    /// buffers on both nodes. `VIDIOC_S_FMT` and `VIDIOC_REQBUFS` are where
    /// a camera that somebody else holds answers EBUSY; once the buffers
    /// are this handle's, nobody else can stream.
    ///
    /// A take that fails gives up whatever it had by then, so that a
    /// capture which could not be resumed does not sit on half a camera.
    pub fn take_buffers(&mut self, count: u32) -> Result<(), CaptureError> {
        let taken = self.request_and_queue(count);
        if taken.is_err() {
            self.give_up();
        }
        taken
    }

    /// Starts both streams on the buffers [`Self::take_buffers`] queued. A
    /// stream that will not start gives the buffers back.
    pub fn begin_streaming(&mut self) -> Result<(), CaptureError> {
        let streaming = self.streamon_both();
        if streaming.is_err() {
            self.give_up();
        }
        streaming
    }

    fn streamon_both(&mut self) -> Result<(), CaptureError> {
        self.ir.streamon().map_err(v4l2_err_to_capture)?;
        if let Some(m) = self.meta.as_mut() {
            m.streamon().map_err(v4l2_err_to_capture)?;
        }
        Ok(())
    }

    fn request_and_queue(&mut self, count: u32) -> Result<(), CaptureError> {
        if self.given_up {
            // The format is the device's, not this handle's: whoever had the
            // camera in between may have left another one.
            let (width, height) = self.requested;
            self.format = self
                .ir
                .negotiate_format(width, height, V4L2_PIX_FMT_GREY)
                .map_err(v4l2_err_to_capture)?;
            self.given_up = false;
        }
        self.phase.restart();
        let n = self
            .ir
            .request_buffers(count)
            .map_err(v4l2_err_to_capture)?;
        self.ir.mmap_buffers().map_err(v4l2_err_to_capture)?;
        for i in 0..n {
            self.ir.requeue(i as usize).map_err(v4l2_err_to_capture)?;
        }

        if let Some(m) = self.meta.as_mut() {
            let mn = m.request_buffers(count).map_err(v4l2_err_to_capture)?;
            m.mmap_buffers().map_err(v4l2_err_to_capture)?;
            for i in 0..mn {
                m.requeue(i as usize).map_err(v4l2_err_to_capture)?;
            }
        }
        Ok(())
    }

    /// Stops streaming and hands the buffers of both nodes back to the
    /// driver; the nodes stay open.
    ///
    /// Stream-off alone is not enough to let anybody else have the camera.
    /// The driver's queue counts as busy for as long as a handle has buffers
    /// allocated in it, streaming or not, and uvcvideo then refuses every
    /// other opener's `VIDIOC_S_FMT` with EBUSY. A stopped enrollment (its
    /// owner on the Review page, or a scan the daemon stopped because nobody
    /// watched it) so kept face authentication out until it was closed.
    fn give_up(&mut self) {
        let streams = [("IR", Some(&mut self.ir)), ("metadata", self.meta.as_mut())];
        for (node, stream) in streams {
            let Some(stream) = stream else { continue };
            if let Err(e) = stream.release_buffers() {
                // No logging dependency in this crate; see `unmap_all`.
                eprintln!(
                    "namtor: the stopped {node} stream keeps its buffers, and the camera \
                     with them, until it is closed: {e}"
                );
            }
        }
        self.given_up = true;
    }

    /// Frames the driver produced that this stream never dequeued, summed
    /// over the life of the stream. Zero on a consumer that keeps up.
    pub fn dropped_frames(&self) -> u64 {
        self.phase.dropped()
    }

    fn dequeue_sof(&mut self) -> Option<u16> {
        let m = self.meta.as_mut()?;
        let (idx, _, _) = m.dequeue().ok()?;
        let buf = m.read_buffer(idx).ok()?;
        let sof = if buf.len() >= 10 {
            Some(u16::from_ne_bytes([buf[8], buf[9]]))
        } else {
            None
        };
        let _ = m.requeue(idx);
        sof
    }
}

impl Streamer for V4l2IrStream {
    fn dropped_frames(&self) -> u64 {
        self.phase.dropped()
    }

    fn take(&mut self, buffer_count: u32) -> Result<(), CaptureError> {
        self.take_buffers(buffer_count)
    }

    fn stream_on(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
        self.begin_streaming()
    }

    fn start(&mut self, buffer_count: u32) -> Result<(), CaptureError> {
        self.start_streaming(buffer_count)
    }

    fn stop(&mut self) {
        self.give_up();
    }

    /// Dequeue one frame and advance the strobe phase by the driver's own
    /// frame-sequence delta.
    ///
    /// [`ParityPolicy`] labels a frame emitter-on or emitter-off from the
    /// parity of this counter. Counting one per dequeue silently assumed the
    /// consumer never misses a frame. It does — see [`PhaseTracker`], which
    /// also records why no shipped consumer was harmed by the resulting
    /// mislabelling, and why the label is worth getting right anyway.
    ///
    /// The driver's `sequence` counts frames it produced, dequeued or not,
    /// so stepping by its delta keeps the phase pinned to the sensor. A
    /// driver that does not report a sequence leaves it at 0, the delta
    /// floors at 1, and the behaviour is exactly the old one.
    fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
        let (idx, ts, sequence) = self.ir.dequeue().map_err(v4l2_err_to_capture)?;
        let buf = self.ir.read_buffer(idx).map_err(v4l2_err_to_capture)?;
        let data = buf.to_vec();
        self.ir.requeue(idx).map_err(v4l2_err_to_capture)?;

        let sof = self.dequeue_sof();
        let frame_index = self.phase.observe(sequence);

        Ok(RawFrame {
            data,
            ts,
            sof,
            frame_index,
        })
    }
}

fn v4l2_err_to_capture(e: crate::v4l2::V4l2Error) -> CaptureError {
    // `From<V4l2Error>` keeps EBUSY typed as `CaptureError::Busy`; everything
    // else flattens to `Device`.
    CaptureError::from(e)
}

#[cfg(test)]
mod dropped_frame_plumbing {
    use super::{IrUvc, ParityPolicy, RawFrame, Streamer};
    use crate::frame::PixFmt;
    use crate::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};

    /// A streamer that claims to have lost frames. Only the plumbing is
    /// under test — that the count reaches a caller holding a
    /// `dyn CaptureSource`, which is how the daemon holds it.
    struct LossyStreamer(u64);

    impl Streamer for LossyStreamer {
        fn dropped_frames(&self) -> u64 {
            self.0
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            Err(CaptureError::NotStarted)
        }
        fn stop(&mut self) {}
    }

    fn caps() -> SourceCaps {
        SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 640,
            height: 360,
            fps: 30,
            has_metadata: false,
        }
    }

    /// The daemon logs this number at stop to explain an empty template set.
    /// A forwarding chain that silently returned 0 would put the explanation
    /// back out of reach.
    #[test]
    fn the_drop_count_reaches_a_dyn_capture_source() {
        let src: Box<dyn CaptureSource> =
            Box::new(IrUvc::new(LossyStreamer(17), ParityPolicy, caps()));
        assert_eq!(src.dropped_frames(), 17);
    }

    /// A streamer that does not implement the method takes the trait's
    /// default, so replay, synthetic and mock sources report no loss rather
    /// than each having to say so.
    struct SilentStreamer;

    impl Streamer for SilentStreamer {
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            Err(CaptureError::NotStarted)
        }
        fn stop(&mut self) {}
    }

    #[test]
    fn a_source_that_cannot_drop_reports_none() {
        let src: Box<dyn CaptureSource> =
            Box::new(IrUvc::new(SilentStreamer, ParityPolicy, caps()));
        assert_eq!(src.dropped_frames(), 0);
    }
}

/// Starting in two steps: take the camera, then let it stream.
#[cfg(test)]
mod two_step_tests {
    use super::{IrUvc, ParityPolicy, RawFrame, Streamer};
    use crate::frame::PixFmt;
    use crate::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// What was asked of a streamer, in order.
    type Calls = Arc<Mutex<Vec<&'static str>>>;

    /// A streamer that writes down what it is asked to do, and can be told
    /// to refuse either step.
    #[derive(Default)]
    struct Recorder {
        calls: Calls,
        camera_is_busy: bool,
        will_not_stream: bool,
    }

    impl Streamer for Recorder {
        fn take(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            self.calls.lock().unwrap().push("take");
            if self.camera_is_busy {
                return Err(CaptureError::Busy(
                    "V4L2 VIDIOC_REQBUFS returned EBUSY".into(),
                ));
            }
            Ok(())
        }
        fn stream_on(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            self.calls.lock().unwrap().push("stream on");
            if self.will_not_stream {
                return Err(CaptureError::Device("VIDIOC_STREAMON: ENOSPC".into()));
            }
            Ok(())
        }
        fn stop(&mut self) {
            self.calls.lock().unwrap().push("stop");
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            Ok(RawFrame {
                data: vec![0; 64],
                ts: Duration::ZERO,
                sof: None,
                frame_index: 0,
            })
        }
    }

    fn caps() -> SourceCaps {
        SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 8,
            height: 8,
            fps: 30,
            has_metadata: false,
        }
    }

    fn source(recorder: Recorder) -> (IrUvc<Recorder, ParityPolicy>, Calls) {
        let calls = Arc::clone(&recorder.calls);
        (IrUvc::new(recorder, ParityPolicy, caps()), calls)
    }

    fn said(calls: &Calls) -> Vec<&'static str> {
        calls.lock().unwrap().clone()
    }

    /// `start` is the two steps one after the other.
    #[test]
    fn start_takes_the_camera_and_then_lets_it_stream() {
        let (mut ir, calls) = source(Recorder::default());
        ir.start().unwrap();
        assert_eq!(said(&calls), ["take", "stream on"]);
        assert!(ir.next_frame().unwrap().is_some());
    }

    /// Between the two steps the camera is this source's and delivers
    /// nothing: the moment a caller has for what must happen before the
    /// first frame, such as lighting an emitter.
    #[test]
    fn a_camera_that_is_taken_does_not_stream_yet() {
        let (mut ir, calls) = source(Recorder::default());

        ir.take().unwrap();
        assert_eq!(said(&calls), ["take"]);
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));

        ir.stream_on().unwrap();
        assert_eq!(said(&calls), ["take", "stream on"], "taken once");
        assert!(ir.next_frame().unwrap().is_some());
    }

    /// Somebody else has the camera: the take says so, and nothing was
    /// started.
    #[test]
    fn a_take_that_is_refused_is_busy_and_starts_nothing() {
        let (mut ir, calls) = source(Recorder {
            camera_is_busy: true,
            ..Recorder::default()
        });
        assert!(matches!(ir.take(), Err(CaptureError::Busy(_))));
        assert_eq!(said(&calls), ["take"]);
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));
        assert!(matches!(ir.start(), Err(CaptureError::Busy(_))));
        assert_eq!(
            said(&calls),
            ["take", "take"],
            "the stream was not asked for"
        );
    }

    /// A stream that will not start leaves the source not started and the
    /// camera not taken: the streamer has given the buffers back, and the
    /// next start takes them afresh.
    #[test]
    fn a_stream_that_will_not_start_is_not_started_and_is_taken_again_next_time() {
        let (mut ir, calls) = source(Recorder {
            will_not_stream: true,
            ..Recorder::default()
        });
        ir.take().unwrap();
        assert!(matches!(ir.stream_on(), Err(CaptureError::Device(_))));
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));

        assert!(ir.start().is_err());
        assert_eq!(said(&calls), ["take", "stream on", "take", "stream on"]);
    }

    /// The second step alone is a whole start: it takes what was not taken.
    #[test]
    fn stream_on_takes_a_camera_that_was_not_taken() {
        let (mut ir, calls) = source(Recorder::default());
        ir.stream_on().unwrap();
        assert_eq!(said(&calls), ["take", "stream on"]);
        assert!(ir.next_frame().unwrap().is_some());
    }

    /// Taking a camera that is streaming starts it over: no frame comes
    /// until the stream is on again.
    #[test]
    fn taking_again_holds_the_frames_until_the_stream_is_on_again() {
        let (mut ir, calls) = source(Recorder::default());
        ir.start().unwrap();
        ir.take().unwrap();
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));
        ir.stream_on().unwrap();
        assert!(ir.next_frame().unwrap().is_some());
        assert_eq!(said(&calls), ["take", "stream on", "take", "stream on"]);
    }

    /// A stop gives the camera up, so the next start takes it again.
    #[test]
    fn a_stopped_source_takes_the_camera_again() {
        let (mut ir, calls) = source(Recorder::default());
        ir.start().unwrap();
        ir.stop();
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));
        ir.stream_on().unwrap();
        assert_eq!(
            said(&calls),
            ["take", "stream on", "stop", "take", "stream on"]
        );
    }

    /// A streamer written before there were two steps knows `start` alone.
    /// It is started by the second step, once, so that it works under a
    /// caller that takes first. (It cannot say "busy" before that, which is
    /// what the first step is for.)
    struct OneStep(Calls);

    impl Streamer for OneStep {
        fn start(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            self.0.lock().unwrap().push("start");
            Ok(())
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            Err(CaptureError::NotStarted)
        }
    }

    #[test]
    fn a_streamer_that_only_knows_start_is_started_by_the_second_step() {
        let calls = Calls::default();
        let mut ir = IrUvc::new(OneStep(Arc::clone(&calls)), ParityPolicy, caps());
        ir.take().unwrap();
        assert!(said(&calls).is_empty(), "nothing to take");
        ir.stream_on().unwrap();
        assert_eq!(said(&calls), ["start"]);

        let calls = Calls::default();
        let mut ir = IrUvc::new(OneStep(Arc::clone(&calls)), ParityPolicy, caps());
        ir.start().unwrap();
        assert_eq!(said(&calls), ["start"], "once, not once per step");
    }
}

#[cfg(test)]
mod phase_tests {
    use super::{EmitterPolicy, ParityPolicy, PhaseTracker};
    use crate::frame::EmitterState;

    fn label(seqs: &[u32]) -> Vec<EmitterState> {
        let mut t = PhaseTracker::default();
        seqs.iter()
            .map(|&s| ParityPolicy.tag(t.observe(s)))
            .collect()
    }

    /// With nothing dropped the labelling is unchanged: frame 0 is lit.
    #[test]
    fn an_unbroken_stream_alternates_from_on() {
        use EmitterState::{Off, On};
        assert_eq!(label(&[0, 1, 2, 3, 4]), vec![On, Off, On, Off, On]);
    }

    /// The regression. One dropped frame is an odd step, so a per-dequeue
    /// counter puts every later frame on the wrong side of the strobe:
    /// sensor frame 3 is emitter-off, but a counter that saw only three
    /// frames calls it index 2 and labels it on. PAD's differential is then
    /// computed backwards and enrollment searches the unlit frames for a
    /// face.
    #[test]
    fn one_dropped_frame_does_not_invert_the_rest_of_the_stream() {
        use EmitterState::{Off, On};
        // Dequeued sequences 0, 1, 3: the driver produced 2 and it was lost.
        assert_eq!(label(&[0, 1, 3]), vec![On, Off, Off]);
        // A whole run after the gap stays pinned to the sensor.
        assert_eq!(label(&[0, 1, 3, 4, 5, 6]), vec![On, Off, Off, On, Off, On]);
    }

    /// An even-length gap happens to preserve parity; it must still be
    /// counted as lost frames.
    #[test]
    fn an_even_gap_keeps_the_phase_and_is_still_counted() {
        use EmitterState::{Off, On};
        assert_eq!(label(&[0, 1, 4]), vec![On, Off, On]);
        let mut t = PhaseTracker::default();
        for s in [0, 1, 4] {
            t.observe(s);
        }
        assert_eq!(t.dropped(), 2, "frames 2 and 3 were produced and lost");
    }

    /// A driver that does not fill in `sequence` leaves it at 0 forever. The
    /// step floors at 1, so such a device behaves exactly as it did before
    /// the sequence was consulted at all.
    #[test]
    fn a_driver_with_no_sequence_falls_back_to_one_per_frame() {
        use EmitterState::{Off, On};
        assert_eq!(label(&[0, 0, 0, 0]), vec![On, Off, On, Off]);
        let mut t = PhaseTracker::default();
        for _ in 0..4 {
            t.observe(0);
        }
        assert_eq!(t.dropped(), 0, "a flat sequence is not evidence of loss");
    }

    /// The driver's counter is u32 and wraps. A wrap is a step of 1, not a
    /// four-billion-frame gap.
    #[test]
    fn the_sequence_wrapping_is_a_step_of_one() {
        let mut t = PhaseTracker::default();
        t.observe(u32::MAX - 1);
        let a = t.observe(u32::MAX);
        let b = t.observe(0);
        assert_eq!(b, a + 1, "wrap must advance by one");
        assert_eq!(t.dropped(), 0);
    }

    /// A stream that starts partway through the driver's counter still
    /// starts its own phase at 0.
    #[test]
    fn the_first_frame_is_always_phase_zero() {
        let mut t = PhaseTracker::default();
        assert_eq!(t.observe(9_001), 0);
        assert_eq!(t.dropped(), 0);
    }

    /// Stop, then Resume: the driver counts the new stream from 0 again.
    /// Read against the last sequence of the stream before, that step back
    /// wrapped into four thousand million lost frames, which is what
    /// `dropped_frames` then answered, and it moved the phase by as many.
    #[test]
    fn a_stream_that_is_started_again_is_not_a_gap() {
        let mut t = PhaseTracker::default();
        for s in [0, 1, 2, 3, 500] {
            t.observe(s);
        }
        assert_eq!(t.dropped(), 496, "what the first stream did lose");

        t.restart();
        for s in [0, 1, 2] {
            t.observe(s);
        }
        assert_eq!(t.dropped(), 496, "a new stream has lost nothing yet");

        t.observe(5);
        assert_eq!(t.dropped(), 498, "and its own gaps are counted on top");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Mock streamer that yields canned frames of alternating brightness.
    struct MockStreamer {
        frames: Vec<RawFrame>,
        next: RefCell<usize>,
    }

    impl MockStreamer {
        fn alternating(n: usize, width: u32, height: u32) -> Self {
            let len = (width * height) as usize;
            let frames = (0..n)
                .map(|i| RawFrame {
                    data: vec![if i % 2 == 0 { 200 } else { 0 }; len],
                    ts: Duration::from_millis(33 * i as u64),
                    sof: Some(i as u16),
                    frame_index: i as u64,
                })
                .collect();
            Self {
                frames,
                next: RefCell::new(0),
            }
        }
    }

    impl Streamer for MockStreamer {
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            let mut n = self.next.borrow_mut();
            if *n >= self.frames.len() {
                return Err(CaptureError::Device("stream exhausted".into()));
            }
            let f = self.frames[*n].clone();
            *n += 1;
            Ok(f)
        }
    }

    fn ir_caps() -> SourceCaps {
        SourceCaps {
            spectrum: crate::source::Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: true,
        }
    }

    #[test]
    fn next_frame_tags_emitter_by_parity() {
        let mock = MockStreamer::alternating(4, 64, 64);
        let mut ir = IrUvc::new(mock, ParityPolicy, ir_caps());
        ir.start().unwrap();

        let f0 = ir.next_frame().unwrap().unwrap();
        assert_eq!(f0.emitter, EmitterState::On, "frame 0 is even -> On");
        assert_eq!(f0.format, PixFmt::Grey8);
        assert_eq!(f0.width, 64);
        assert_eq!(f0.sof, Some(0));

        let f1 = ir.next_frame().unwrap().unwrap();
        assert_eq!(f1.emitter, EmitterState::Off, "frame 1 is odd -> Off");
        assert_eq!(f1.sof, Some(1));

        let f2 = ir.next_frame().unwrap().unwrap();
        assert_eq!(f2.emitter, EmitterState::On);

        let f3 = ir.next_frame().unwrap().unwrap();
        assert_eq!(f3.emitter, EmitterState::Off);
    }

    #[test]
    fn caps_report_ir_spectrum() {
        let mock = MockStreamer::alternating(1, 64, 64);
        let ir = IrUvc::new(mock, ParityPolicy, ir_caps());
        assert_eq!(ir.caps().spectrum, crate::source::Spectrum::Ir);
        assert!(ir.caps().has_metadata);
    }

    #[test]
    fn next_frame_before_start_is_not_started_error() {
        let mock = MockStreamer::alternating(1, 64, 64);
        let mut ir = IrUvc::new(mock, ParityPolicy, ir_caps());
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));
    }

    #[test]
    fn stop_then_next_is_not_started() {
        let mock = MockStreamer::alternating(2, 64, 64);
        let mut ir = IrUvc::new(mock, ParityPolicy, ir_caps());
        ir.start().unwrap();
        ir.stop();
        assert!(matches!(ir.next_frame(), Err(CaptureError::NotStarted)));
    }

    #[test]
    fn validate_passes_on_well_formed_frame() {
        let mock = MockStreamer::alternating(1, 64, 64);
        let mut ir = IrUvc::new(mock, ParityPolicy, ir_caps());
        ir.start().unwrap();
        let f = ir.next_frame().unwrap().unwrap();
        f.validate().expect("64x64 Grey8 frame must validate");
    }

    #[test]
    fn unknown_policy_tags_all_frames_unknown() {
        let mock = MockStreamer::alternating(2, 64, 64);
        let mut ir = IrUvc::new(mock, UnknownPolicy, ir_caps());
        ir.start().unwrap();
        for _ in 0..2 {
            let f = ir.next_frame().unwrap().unwrap();
            assert_eq!(f.emitter, EmitterState::Unknown);
        }
    }

    #[test]
    #[ignore = "requires the reference camera; run with NAMTOR_HW_TEST=1"]
    fn live_ir_stream_dequeues_alternating_frames() {
        if std::env::var("NAMTOR_HW_TEST").is_err() {
            eprintln!("NAMTOR_HW_TEST not set; skipping");
            return;
        }
        let mut stream = V4l2IrStream::open(
            Path::new("/dev/video2"),
            Some(Path::new("/dev/video3")),
            640,
            360,
        )
        .expect("open /dev/video2 + /dev/video3");
        stream.start_streaming(4).expect("start streaming");

        let mut on_seen = false;
        let mut off_seen = false;
        for _ in 0..4 {
            let raw = stream.next_raw().expect("next_raw");
            assert_eq!(raw.data.len(), 230_400);
            if raw.frame_index.is_multiple_of(2) {
                on_seen = true;
            } else {
                off_seen = true;
            }
            if raw.sof.is_some() {
                eprintln!("frame {} sof={:?}", raw.frame_index, raw.sof);
            }
        }
        assert!(on_seen && off_seen, "must see both parity phases");
    }

    /// A stopped stream must not keep the camera, and must get it back.
    /// Written with the change it pins (issue #59) and not run then: it
    /// needs the camera.
    #[test]
    #[ignore = "requires the reference camera; run with NAMTOR_HW_TEST=1"]
    fn live_a_stopped_stream_gives_the_camera_up_and_takes_it_back() {
        if std::env::var("NAMTOR_HW_TEST").is_err() {
            eprintln!("NAMTOR_HW_TEST not set; skipping");
            return;
        }
        let open = || {
            V4l2IrStream::open(
                Path::new("/dev/video2"),
                Some(Path::new("/dev/video3")),
                640,
                360,
            )
        };
        let mut first = open().expect("open /dev/video2 + /dev/video3");
        first.start_streaming(4).expect("start streaming");
        assert_eq!(first.next_raw().expect("next_raw").data.len(), 230_400);
        assert!(
            matches!(open(), Err(CaptureError::Busy(_))),
            "while one stream runs, a second open is refused as busy"
        );

        Streamer::stop(&mut first);
        {
            let mut second = open().expect("a stopped stream must not keep the camera");
            second
                .start_streaming(4)
                .expect("the second holder streams");
            assert_eq!(second.next_raw().expect("next_raw").data.len(), 230_400);
            assert!(
                matches!(first.start_streaming(4), Err(CaptureError::Busy(_))),
                "the stopped stream cannot be resumed under the second holder"
            );
        }

        // Back in two steps, as the daemon resumes: the buffers first,
        // which is where a busy camera would say so, then the stream.
        first
            .take_buffers(4)
            .expect("take the camera once it is free again");
        assert!(
            matches!(open(), Err(CaptureError::Busy(_))),
            "a camera that is taken is busy for everybody else before it streams"
        );
        first.begin_streaming().expect("stream");
        assert_eq!(first.next_raw().expect("next_raw").data.len(), 230_400);
    }
}
