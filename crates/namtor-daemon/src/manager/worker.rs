// SPDX-License-Identifier: GPL-3.0-only
//! Per-session enrollment worker thread (plan task 5).
//!
//! [`spawn_worker`] moves an [`EnrollmentCapture`] into a dedicated
//! `std::thread` that exclusively owns it. The manager service holds only a
//! lightweight [`WorkerHandle`] (command sender + join handle + the worker's
//! [`WorkerStatus`] + the preview for the session's owner) — never the
//! capture itself. Communication
//! uses bounded `std::sync::mpsc` (commands) and a bounded
//! `Mutex<VecDeque>` + `Condvar` (events) so the worker never blocks on a
//! full event queue: when the queue is full, the oldest [`WorkerEvent::Progress`]
//! is dropped (terminal events always get through).
//!
//! Every command is answered with exactly one event, except
//! [`WorkerCommand::Shutdown`], which is answered by the thread ending.
//!
//! A worker stops capturing on its own when nobody has looked at it for
//! [`UNWATCHED_LIMIT`] (issue #57).
//
// allow: SIZE_OK — single cohesive worker concept (thread + channels + clock +
// handle + registry + tests). Splitting would fragment one state machine across
// files; the event queue, clock, and handle are integral to the worker loop.

use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use namtor_store::template::Template;

use crate::dbus::ApiError;
use crate::manager::observation::{self, CaptureObservation, GuidanceProgress};
use crate::manager::session::{
    CapturePhase, EnrollmentCapture, PreviewFrame, PreviewSlot, ResumeError, ReviewSnapshot,
};

/// Minimum interval between [`WorkerEvent::Progress`] emissions (plan: 250 ms).
pub const PROGRESS_INTERVAL_MS: u64 = 250;
const CMD_CHANNEL_CAP: usize = 16;
const EVENT_CHANNEL_CAP: usize = 32;
const RECV_TIMEOUT_MS: u64 = 50;
const JOIN_TIMEOUT_SECS: u64 = 5;

/// How long a session goes on capturing while its owner asks for neither
/// progress nor a preview frame (issue #57). After that the worker stops the
/// capture, which darkens the emitter, and the session waits, stopped and
/// reviewable, to be resumed, saved or cancelled.
///
/// Not a limit on a scan: one that is being watched runs for as long as it is
/// watched. The settings app asks for progress every 500 ms and for a frame
/// every 100 ms, so this is ten of the slower of its two polls: long enough
/// for an app that stutters, short enough that a hung or abandoned one does
/// not keep the camera from a login for long.
pub const UNWATCHED_LIMIT: Duration = Duration::from_secs(5);

/// Commands sent from the manager to the worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerCommand {
    /// Stop capturing. Answered with [`WorkerEvent::ReviewReady`].
    Stop,
    /// Capture again. Answered with [`WorkerEvent::Resumed`].
    Resume,
    /// Answered with [`WorkerEvent::ReviewReady`].
    Review,
    /// Hand over the templates of a stopped session, which stays as it is:
    /// whoever asked ends it once they are stored (issue #53). Answered with
    /// [`WorkerEvent::Committed`].
    Commit,
    /// End the session. Answered with [`WorkerEvent::Cancelled`].
    Cancel,
    /// End the session without a word.
    Shutdown,
}

/// Events emitted by the worker thread to the manager.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Progress(GuidanceProgress),
    ReviewReady(ReviewSnapshot),
    Resumed,
    Committed(Vec<Template>),
    Cancelled,
    /// A command could not be carried out. The session is as it was.
    Refused(String),
    /// Capturing could not be taken up again because somebody else has the
    /// camera. The session is as it was, and the command can be given again.
    /// Its own event so that the refusal keeps its name out to the client
    /// (`org.namtor.Error.CameraBusy`).
    CameraBusy(String),
    /// The capture failed and the worker has ended; what it had gathered is
    /// gone. Nothing follows this event.
    Error(String),
    Exhausted,
}

/// Why a command did not reach a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The worker thread has ended; nothing will ever answer.
    Exited,
    /// The worker has not taken the commands it was sent before: it is
    /// stuck in the camera.
    Backlog,
}

impl From<SendError> for ApiError {
    fn from(e: SendError) -> Self {
        ApiError::State(
            match e {
                SendError::Exited => "worker thread exited",
                SendError::Backlog => "worker is not answering",
            }
            .into(),
        )
    }
}

/// What a worker shows of itself without being asked, and where it is told
/// that its owner is looking.
///
/// The service reads and writes this while it answers a D-Bus call; a word
/// with the worker thread would wait behind a frame.
#[derive(Clone)]
pub struct WorkerStatus(Arc<StatusInner>);

struct StatusInner {
    phase: Mutex<CapturePhase>,
    /// Set by whoever answers the session's owner; taken by the worker.
    watched: AtomicBool,
    /// Set by the handle when the session is over. The worker looks at it
    /// between two frames, so it ends even when it has a queue full of
    /// commands that it did not get to.
    ending: AtomicBool,
    exited: AtomicBool,
    latest_progress: Mutex<Option<GuidanceProgress>>,
}

impl WorkerStatus {
    fn new(phase: CapturePhase) -> Self {
        Self(Arc::new(StatusInner {
            phase: Mutex::new(phase),
            watched: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            latest_progress: Mutex::new(None),
        }))
    }

    /// The session's owner has just asked for progress or for a frame.
    pub fn note_watched(&self) {
        self.0.watched.store(true, Ordering::SeqCst);
    }

    /// The phase the capture was in when the worker last looked. Up to date
    /// by the time the worker's answer to a command can be read.
    pub fn phase(&self) -> CapturePhase {
        *lock(&self.0.phase)
    }

    /// Whether the worker thread has ended. By then it has dropped the
    /// capture, and with it the camera.
    pub fn has_exited(&self) -> bool {
        self.0.exited.load(Ordering::SeqCst)
    }

    /// The progress last reported.
    pub fn latest_progress(&self) -> Option<GuidanceProgress> {
        lock(&self.0.latest_progress).clone()
    }

    fn set_phase(&self, phase: CapturePhase) {
        *lock(&self.0.phase) = phase;
    }

    fn take_watched(&self) -> bool {
        self.0.watched.swap(false, Ordering::SeqCst)
    }

    fn end(&self) {
        self.0.ending.store(true, Ordering::SeqCst);
    }

    fn is_ending(&self) -> bool {
        self.0.ending.load(Ordering::SeqCst)
    }

    fn set_progress(&self, progress: GuidanceProgress) {
        *lock(&self.0.latest_progress) = Some(progress);
    }

    fn mark_exited(&self) {
        self.0.exited.store(true, Ordering::SeqCst);
    }
}

/// Marks the worker as ended when its thread lets go of it, whether the loop
/// returned or unwound.
struct MarkExited(WorkerStatus);

impl Drop for MarkExited {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}

impl WorkerEvent {
    fn is_progress(&self) -> bool {
        matches!(self, WorkerEvent::Progress(_))
    }
}

/// Injectable clock for the worker loop. Tests use [`MockWorkerClock`].
pub trait WorkerClock: Send {
    fn now(&self) -> Instant;
    fn sleep(&self, dur: Duration);
}

/// Real-time clock that actually sleeps.
pub struct SystemWorkerClock;
impl WorkerClock for SystemWorkerClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, dur: Duration) {
        thread::sleep(dur);
    }
}

/// Deterministic virtual clock for tests. `sleep()` advances virtual time.
#[derive(Debug, Clone)]
pub struct MockWorkerClock {
    t: Arc<Mutex<Instant>>,
}
impl MockWorkerClock {
    pub fn new(start: Instant) -> Self {
        Self {
            t: Arc::new(Mutex::new(start)),
        }
    }
    pub fn advance(&self, d: Duration) {
        *lock(&self.t) += d;
    }
    pub fn shared_instant(&self) -> Arc<Mutex<Instant>> {
        Arc::clone(&self.t)
    }
}
impl WorkerClock for MockWorkerClock {
    fn now(&self) -> Instant {
        *lock(&self.t)
    }
    fn sleep(&self, dur: Duration) {
        self.advance(dur);
    }
}

// --- Bounded event queue (drop-oldest-progress on overflow) ---

#[derive(Debug)]
struct BoundedEventQueue {
    inner: Mutex<VecDeque<WorkerEvent>>,
    cvar: Condvar,
    cap: usize,
}

impl BoundedEventQueue {
    fn new(cap: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::with_capacity(cap)),
            cvar: Condvar::new(),
            cap,
        }
    }

    fn push(&self, event: WorkerEvent) {
        let mut q = lock(&self.inner);
        if q.len() >= self.cap {
            if event.is_progress() {
                drop_oldest_progress(&mut q);
            } else {
                while q.len() >= self.cap {
                    match q.pop_front() {
                        Some(WorkerEvent::Progress(_)) => continue,
                        Some(other) => {
                            q.push_front(other);
                            q.pop_front();
                        }
                        None => break,
                    }
                }
            }
        }
        q.push_back(event);
        self.cvar.notify_one();
    }

    fn recv_timeout(&self, timeout: Duration) -> Option<WorkerEvent> {
        let mut q = lock(&self.inner);
        if !q.is_empty() {
            return q.pop_front();
        }
        let (q2, _) = match self.cvar.wait_timeout(q, timeout) {
            Ok(r) => r,
            Err(e) => e.into_inner(),
        };
        let mut q2 = q2;
        q2.pop_front()
    }

    fn try_recv(&self) -> Option<WorkerEvent> {
        lock(&self.inner).pop_front()
    }
}

fn drop_oldest_progress(q: &mut VecDeque<WorkerEvent>) {
    if let Some(pos) = q.iter().position(|e| e.is_progress()) {
        q.remove(pos);
    } else {
        q.pop_front();
    }
}

/// Receiver end of the event queue.
#[derive(Debug, Clone)]
pub struct EventReceiver {
    queue: Arc<BoundedEventQueue>,
}
impl EventReceiver {
    pub fn recv_timeout(&self, timeout: Duration) -> Option<WorkerEvent> {
        self.queue.recv_timeout(timeout)
    }
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.queue.try_recv()
    }
    pub fn drain(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Some(e) = self.try_recv() {
            out.push(e);
        }
        out
    }
}

// --- WorkerHandle ---

pub struct WorkerHandle {
    cmd_tx: SyncSender<WorkerCommand>,
    handle: Option<JoinHandle<()>>,
    status: WorkerStatus,
    /// The capture's own preview slot. Unlike `latest_progress` the worker
    /// loop does not copy into it: the capture writes it on every pump and
    /// empties it wherever it stops capturing, so there is one frame in
    /// memory and one place that decides when it goes.
    latest_preview: PreviewSlot,
}
impl WorkerHandle {
    /// Queue `cmd` for the worker. Never waits: a worker that is stuck in
    /// the camera does not take commands, and whoever sends them answers
    /// D-Bus calls for everybody.
    pub fn send_command(&self, cmd: WorkerCommand) -> Result<(), SendError> {
        self.cmd_tx.try_send(cmd).map_err(|e| match e {
            TrySendError::Full(_) => SendError::Backlog,
            TrySendError::Disconnected(_) => SendError::Exited,
        })
    }
    pub fn latest_progress(&self) -> Option<GuidanceProgress> {
        self.status.latest_progress()
    }
    /// A second handle on what the worker shows of itself.
    pub fn status(&self) -> WorkerStatus {
        self.status.clone()
    }
    /// The picture the session's owner may be shown, while the worker is
    /// capturing. See [`PreviewFrame`] for who that is and on what terms.
    pub fn latest_preview(&self) -> Option<PreviewFrame> {
        self.latest_preview.get()
    }
    pub fn join(&mut self, timeout: Duration) -> bool {
        let handle = match self.handle.take() {
            Some(h) => h,
            None => return true,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });
        rx.recv_timeout(timeout).is_ok()
    }
    /// Tell the worker to end and wait for it, for a bounded time. `false`
    /// if it has not ended by then: it is still holding the capture.
    pub fn shutdown_and_join(&mut self) -> bool {
        self.tell_to_end();
        self.join(Duration::from_secs(JOIN_TIMEOUT_SECS))
    }
    /// The flag is what ends the worker; the command only wakes one that is
    /// waiting for commands, and is lost without harm if the queue is full.
    fn tell_to_end(&self) {
        self.status.end();
        let _ = self.cmd_tx.try_send(WorkerCommand::Shutdown);
    }
}
impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.tell_to_end();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// --- WorkerRegistry: one session per UID ---

pub struct WorkerRegistry {
    workers: HashMap<u32, WorkerHandle>,
}
impl WorkerRegistry {
    pub fn new() -> Self {
        Self {
            workers: HashMap::new(),
        }
    }
    pub fn start<C: WorkerClock + 'static>(
        &mut self,
        uid: u32,
        capture: EnrollmentCapture,
        clock: C,
    ) -> Result<EventReceiver, ApiError> {
        self.start_watched(uid, capture, clock, UNWATCHED_LIMIT)
            .map(|(rx, _status)| rx)
    }
    /// As [`Self::start`], with the time the session may go unwatched given
    /// and the worker's status handed back.
    pub fn start_watched<C: WorkerClock + 'static>(
        &mut self,
        uid: u32,
        capture: EnrollmentCapture,
        clock: C,
        unwatched_limit: Duration,
    ) -> Result<(EventReceiver, WorkerStatus), ApiError> {
        if self.workers.contains_key(&uid) {
            return Err(ApiError::SessionBusy(uid));
        }
        let (handle, rx) = spawn_worker_unwatched_for(capture, clock, unwatched_limit);
        let status = handle.status();
        self.workers.insert(uid, handle);
        Ok((rx, status))
    }
    pub fn remove(&mut self, uid: u32) -> Option<WorkerHandle> {
        self.workers.remove(&uid)
    }
    pub fn contains(&self, uid: u32) -> bool {
        self.workers.contains_key(&uid)
    }
    pub fn len(&self) -> usize {
        self.workers.len()
    }
    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }
    /// Queue `cmd` for `uid`'s worker. A uid with no worker has nothing
    /// that will answer, which is what [`SendError::Exited`] says.
    pub fn send_command(&self, uid: u32, cmd: WorkerCommand) -> Result<(), SendError> {
        self.workers
            .get(&uid)
            .ok_or(SendError::Exited)
            .and_then(|h| h.send_command(cmd))
    }
    pub fn shutdown_all(&mut self) {
        let workers = std::mem::take(&mut self.workers);
        for (_, mut h) in workers {
            h.shutdown_and_join();
        }
    }
}
impl Default for WorkerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// --- spawn_worker ---

/// Start a worker for `capture`, which stops capturing when nobody has
/// watched it for [`UNWATCHED_LIMIT`].
pub fn spawn_worker<C: WorkerClock + 'static>(
    capture: EnrollmentCapture,
    clock: C,
) -> (WorkerHandle, EventReceiver) {
    spawn_worker_unwatched_for(capture, clock, UNWATCHED_LIMIT)
}

/// As [`spawn_worker`], with the time the capture may go unwatched given.
/// The limit is measured on `clock`.
pub fn spawn_worker_unwatched_for<C: WorkerClock + 'static>(
    capture: EnrollmentCapture,
    clock: C,
    unwatched_limit: Duration,
) -> (WorkerHandle, EventReceiver) {
    let (cmd_tx, cmd_rx) = sync_channel::<WorkerCommand>(CMD_CHANNEL_CAP);
    let queue = Arc::new(BoundedEventQueue::new(EVENT_CHANNEL_CAP));
    let status = WorkerStatus::new(capture.phase());
    let queue_clone = Arc::clone(&queue);
    let status_clone = status.clone();
    let latest_preview = capture.preview_slot();
    let handle = thread::spawn(move || {
        // Dropped after the loop has returned, and so after the capture the
        // loop owned: once the worker is seen to have ended, the camera is
        // closed.
        let _exited = MarkExited(status_clone.clone());
        worker_loop(
            capture,
            cmd_rx,
            queue_clone,
            &status_clone,
            clock,
            unwatched_limit,
        );
    });
    let worker_handle = WorkerHandle {
        cmd_tx,
        handle: Some(handle),
        status,
        latest_preview,
    };
    (worker_handle, EventReceiver { queue })
}

// --- worker loop ---

enum CmdOutcome {
    Continue,
    /// Capturing was taken up again at the owner's request.
    Resumed,
    Exit,
}

fn worker_loop(
    mut capture: EnrollmentCapture,
    cmd_rx: std::sync::mpsc::Receiver<WorkerCommand>,
    events: Arc<BoundedEventQueue>,
    status: &WorkerStatus,
    clock: impl WorkerClock,
    unwatched_limit: Duration,
) {
    let interval = Duration::from_millis(PROGRESS_INTERVAL_MS);
    let mut last_emit: Option<Instant> = None;
    let mut exhausted = false;
    // Whoever started the session was there a moment ago.
    let mut last_watched = clock.now();
    loop {
        if status.is_ending() {
            capture.cancel();
            status.set_phase(capture.phase());
            return;
        }
        status.set_phase(capture.phase());
        if capture.phase() == CapturePhase::Capturing {
            let now = clock.now();
            if status.take_watched() {
                last_watched = now;
            } else if now.duration_since(last_watched) >= unwatched_limit {
                stop_unwatched(&mut capture, unwatched_limit);
                status.set_phase(capture.phase());
                // Counted afresh, so that a capture that would not stop is
                // asked again in a while and not in a tight loop.
                last_watched = now;
                continue;
            }
        }
        let pumping = !exhausted && capture.phase() == CapturePhase::Capturing;
        let cmd = if pumping {
            match cmd_rx.try_recv() {
                Ok(cmd) => Some(cmd),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    capture.cancel();
                    return;
                }
            }
        } else {
            match cmd_rx.recv_timeout(Duration::from_millis(RECV_TIMEOUT_MS)) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    capture.cancel();
                    return;
                }
            }
        };
        if let Some(cmd) = cmd {
            match handle_command(cmd, &mut capture, &events, status, &mut exhausted) {
                CmdOutcome::Continue => {}
                // Asking to capture is looking.
                CmdOutcome::Resumed => last_watched = clock.now(),
                CmdOutcome::Exit => return,
            }
            continue;
        }
        if !pumping {
            continue;
        }
        let result = catch_unwind(AssertUnwindSafe(|| capture.pump()));
        match result {
            Ok(Ok(Some(snapshot))) => {
                let progress = compute_progress(&snapshot, &capture);
                maybe_emit_progress(&events, status, &clock, &mut last_emit, interval, progress);
            }
            Ok(Ok(None)) => {
                exhausted = true;
                events.push(WorkerEvent::Exhausted);
            }
            Ok(Err(e)) => {
                capture.cancel();
                status.set_phase(capture.phase());
                events.push(WorkerEvent::Error(e.to_string()));
                return;
            }
            Err(_) => {
                capture.cancel();
                status.set_phase(capture.phase());
                events.push(WorkerEvent::Error("capture pump panicked".into()));
                return;
            }
        }
    }
}

/// Stop a capture nobody has watched for `limit` (issue #57). The session
/// stays: stopped, with what it has gathered, as if its owner had pressed
/// Stop.
fn stop_unwatched(capture: &mut EnrollmentCapture, limit: Duration) {
    match capture.stop() {
        Ok(()) => tracing::info!(
            uid = capture.target_uid(),
            unwatched_secs = limit.as_secs_f32(),
            "enrollment capture stopped: nobody asked for progress or a preview"
        ),
        // Only a session that is not capturing refuses to stop, and this is
        // called for one that is.
        Err(e) => tracing::warn!(error = %e, "an unwatched capture would not stop"),
    }
}

/// Carry out `cmd` and answer it. The phase the command left the capture in
/// is published before the answer, so that whoever reads the answer reads
/// the phase that goes with it.
fn handle_command(
    cmd: WorkerCommand,
    capture: &mut EnrollmentCapture,
    events: &Arc<BoundedEventQueue>,
    status: &WorkerStatus,
    exhausted: &mut bool,
) -> CmdOutcome {
    let refused = |e: ApiError| WorkerEvent::Refused(e.to_string());
    let (answer, outcome) = match cmd {
        WorkerCommand::Stop => (
            capture
                .stop()
                .and_then(|()| capture.review_snapshot())
                .map_or_else(refused, WorkerEvent::ReviewReady),
            CmdOutcome::Continue,
        ),
        // A capture that is running already is what was asked for. Its
        // owner asked twice, or does not know that it never stopped.
        WorkerCommand::Resume if capture.phase() == CapturePhase::Capturing => {
            (WorkerEvent::Resumed, CmdOutcome::Resumed)
        }
        WorkerCommand::Resume => match capture.resume() {
            Ok(()) => {
                *exhausted = false;
                (WorkerEvent::Resumed, CmdOutcome::Resumed)
            }
            Err(ResumeError::CameraBusy(detail)) => {
                (WorkerEvent::CameraBusy(detail), CmdOutcome::Continue)
            }
            Err(ResumeError::Refused(e)) => (refused(e), CmdOutcome::Continue),
        },
        WorkerCommand::Review => (
            capture
                .review_snapshot()
                .map_or_else(refused, WorkerEvent::ReviewReady),
            CmdOutcome::Continue,
        ),
        WorkerCommand::Commit => (
            capture
                .templates_for_commit()
                .map_or_else(refused, |finished| {
                    WorkerEvent::Committed(finished.templates)
                }),
            CmdOutcome::Continue,
        ),
        WorkerCommand::Cancel => {
            capture.cancel();
            (WorkerEvent::Cancelled, CmdOutcome::Exit)
        }
        WorkerCommand::Shutdown => {
            capture.cancel();
            status.set_phase(capture.phase());
            return CmdOutcome::Exit;
        }
    };
    status.set_phase(capture.phase());
    events.push(answer);
    outcome
}

fn maybe_emit_progress(
    events: &Arc<BoundedEventQueue>,
    status: &WorkerStatus,
    clock: &impl WorkerClock,
    last_emit: &mut Option<Instant>,
    interval: Duration,
    progress: GuidanceProgress,
) {
    let now = clock.now();
    let should_emit = match last_emit {
        None => true,
        Some(prev) => now.duration_since(*prev) >= interval,
    };
    if should_emit {
        status.set_progress(progress.clone());
        events.push(WorkerEvent::Progress(progress));
        *last_emit = Some(now);
    }
}

/// Project one pump's snapshot into the wire-safe progress struct.
///
/// The observation is built from the real per-frame measurements carried on
/// the snapshot. It used to be built by copying `snapshot.quality` — a
/// three-valued `QualityLabel` — into four of the six observation fields and
/// hardcoding `landmark_stability: 100`. Because the quality weights sum to
/// 1.0 that made `quality_percent` able to return only 20, 50 or 85, and left
/// six of the nine guidance variants unreachable.
///
/// When no frame has been measured yet — before the first pump, or after a
/// frame in which no face was detected — there is nothing to advise about, so
/// the default observation is used and the guidance reads `Centering`.
fn compute_progress(
    snapshot: &crate::manager::session::ProgressSnapshot,
    capture: &EnrollmentCapture,
) -> GuidanceProgress {
    let frames_seen = snapshot.frames_captured;
    // Real monotonic counters. `reservoir_len()` is capped at `max_reservoir`,
    // so deriving accepted from it froze the count once the reservoir filled
    // and reported every later frame — including frames that evicted a worse
    // candidate — as rejected.
    let frames_accepted = snapshot.frames_accepted;
    let frames_rejected = snapshot.frames_rejected;
    // USA-0b: the capture screen must report the SAME quantity as the review
    // screen. `snapshot.coverage_percent` is reservoir fill, which hits 100%
    // once the bounded reservoir is full no matter how alike the candidates
    // are; diversity is how much of the range of head turns the kept frames
    // cover (`EnrollmentCapture::diversity_percent`).
    let diversity_percent = capture.diversity_percent().min(100);
    let obs = match snapshot.metrics {
        Some(m) => observation::observation_from(&m, diversity_percent),
        // No face in the latest frame: nothing about that frame to report.
        // The diversity is the reservoir's, though, and a frame going by
        // without a face in it has not changed the reservoir.
        None => CaptureObservation {
            embedding_spread: diversity_percent.min(100) as u8,
            ..CaptureObservation::default()
        },
    };
    observation::project(&obs, frames_seen, frames_accepted, frames_rejected)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::observation::Guidance;
    use crate::manager::session::MockEmbedSource;
    use namtor_capture::frame::{EmitterState, Frame, PixFmt};
    use namtor_capture::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};

    struct MockSource {
        frames: Vec<Frame>,
        idx: usize,
        served: usize,
        max_serve: usize,
        started: bool,
        clock_t: Option<Arc<Mutex<Instant>>>,
        frame_interval: Duration,
        error_after: Option<usize>,
    }
    impl MockSource {
        fn finite(frames: Vec<Frame>) -> Self {
            let len = frames.len();
            Self {
                frames,
                idx: 0,
                served: 0,
                max_serve: len,
                started: false,
                clock_t: None,
                frame_interval: Duration::ZERO,
                error_after: None,
            }
        }
        fn circular(frames: Vec<Frame>, count: usize) -> Self {
            Self {
                frames,
                idx: 0,
                served: 0,
                max_serve: count,
                started: false,
                clock_t: None,
                frame_interval: Duration::ZERO,
                error_after: None,
            }
        }
        fn with_clock(mut self, clock: &MockWorkerClock, interval: Duration) -> Self {
            self.clock_t = Some(clock.shared_instant());
            self.frame_interval = interval;
            self
        }
        fn error_after_n(mut self, n: usize) -> Self {
            self.error_after = Some(n);
            self
        }
    }
    impl CaptureSource for MockSource {
        fn caps(&self) -> SourceCaps {
            SourceCaps {
                spectrum: Spectrum::Ir,
                format: PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            self.started = true;
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            if let Some(t) = &self.clock_t {
                *lock(t) += self.frame_interval;
            }
            if let Some(err_at) = self.error_after {
                if self.served >= err_at {
                    return Err(CaptureError::Device("mock source error".into()));
                }
            }
            if self.max_serve > 0 && self.served >= self.max_serve {
                return Ok(None);
            }
            if self.frames.is_empty() {
                return Ok(None);
            }
            let f = self.frames[self.idx % self.frames.len()].clone();
            self.idx += 1;
            self.served += 1;
            Ok(Some(f))
        }
        fn stop(&mut self) {
            self.started = false;
        }
    }

    fn grey_frame(byte: u8) -> Frame {
        Frame {
            data: vec![byte; 64],
            format: PixFmt::Grey8,
            width: 8,
            height: 8,
            ts_mono: Duration::from_millis(0),
            sof: None,
            emitter: EmitterState::On,
            quality: None,
        }
    }
    fn make_capture(frames: Vec<Frame>, max_reservoir: usize) -> EnrollmentCapture {
        let capture = Box::new(MockSource::finite(frames));
        let embed = Box::new(MockEmbedSource::new(8));
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            max_reservoir,
        )
    }
    fn make_capture_circular(
        frames: Vec<Frame>,
        count: usize,
        max_reservoir: usize,
    ) -> EnrollmentCapture {
        let capture = Box::new(MockSource::circular(frames, count));
        let embed = Box::new(MockEmbedSource::new(8));
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(capture),
            Some(embed),
            max_reservoir,
        )
    }
    fn collect_events(rx: &EventReceiver, timeout: Duration) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(e) = rx.recv_timeout(Duration::from_millis(100)) {
                out.push(e);
            }
        }
        out
    }
    fn wait_for_event(rx: &EventReceiver, timeout: Duration) -> Option<WorkerEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(e) = rx.recv_timeout(Duration::from_millis(50)) {
                return Some(e);
            }
        }
        None
    }
    fn wait_for_non_progress(rx: &EventReceiver, timeout: Duration) -> Option<WorkerEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(e) = rx.recv_timeout(Duration::from_millis(50)) {
                if !matches!(e, WorkerEvent::Progress(_)) {
                    return Some(e);
                }
            }
        }
        None
    }
    /// Drain until `predicate` matches, skipping stale terminal events from
    /// pre-command source exhaustion. Returns `None` on timeout.
    fn wait_for_matching<F: Fn(&WorkerEvent) -> bool>(
        rx: &EventReceiver,
        predicate: F,
        timeout: Duration,
    ) -> Option<WorkerEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(e) = rx.recv_timeout(Duration::from_millis(50)) {
                if predicate(&e) {
                    return Some(e);
                }
            }
        }
        None
    }
    /// A worker for a test that is not about who is watching, and whose
    /// clock runs faster than any test could keep looking.
    fn spawn_never_unwatched(
        capture: EnrollmentCapture,
        clock: MockWorkerClock,
    ) -> (WorkerHandle, EventReceiver) {
        spawn_worker_unwatched_for(capture, clock, Duration::MAX)
    }
    fn count_progress(events: &[WorkerEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, WorkerEvent::Progress(_)))
            .count()
    }

    /// Embedder whose outputs are near-identical, and whose every frame looks
    /// straight ahead: one head turn of five, so the variety is a fifth while
    /// the reservoir still fills to 100%. That divergence is exactly the
    /// USA-0b regime — reservoir fill and the head turns covered are
    /// different quantities and must never share the "diversity" label.
    #[derive(Default)]
    struct NearIdenticalEmbed {
        n: usize,
    }
    impl crate::manager::session::EmbedSource for NearIdenticalEmbed {
        fn embed(
            &mut self,
            _frame: &Frame,
        ) -> Result<Option<(Vec<f32>, namtor_recog::FrameMetrics)>, crate::dbus::ApiError> {
            let mut v = vec![1.0_f32; 8];
            v[self.n % 8] += 0.6;
            self.n += 1;
            Ok(Some((v, MockEmbedSource::nominal_metrics(0.8))))
        }
    }

    /// Issue #44: "Angle variety" belongs to the frames kept so far, not to
    /// the frame that just went by. A frame with no face in it used to send
    /// the value to the wizard as 0, and the owner watched it jump back to 0
    /// again and again.
    #[test]
    fn a_frame_without_a_face_does_not_zero_the_variety_gathered_so_far() {
        let frames: Vec<Frame> = (0..40).map(|i| grey_frame(110 + (i % 20))).collect();
        let mut capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(MockSource::finite(frames))),
            Some(Box::new(NearIdenticalEmbed::default())),
            40,
        );
        capture.pump_until_exhausted().unwrap();
        let gathered = capture.diversity_percent();
        assert!(gathered > 0, "fixture must have some variety to lose");

        // The latest frame had no face: no measurements.
        let mut snap = capture.snapshot();
        snap.metrics = None;
        let progress = compute_progress(&snap, &capture);

        assert_eq!(progress.diversity_percent, gathered);
        assert_eq!(
            progress.guidance,
            observation::Guidance::Centering,
            "with no face in view the advice is still to get into the picture"
        );
    }

    #[test]
    fn capture_and_review_report_the_same_diversity_metric() {
        let frames: Vec<Frame> = (0..40).map(|i| grey_frame(110 + (i % 20))).collect();
        let mut capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(MockSource::finite(frames))),
            Some(Box::new(NearIdenticalEmbed::default())),
            40,
        );
        capture.pump_until_exhausted().unwrap();

        let snap = capture.snapshot();
        assert_eq!(
            snap.coverage_percent, 100,
            "fixture must fill the reservoir, otherwise it does not exercise the bug"
        );
        let progress = compute_progress(&snap, &capture);

        capture.stop().unwrap();
        let review = capture.review_snapshot().unwrap();
        // Every frame of the fixture looks straight ahead: one head turn of
        // five, however full the reservoir is.
        assert_eq!(
            review.diversity_percent, 20,
            "fixture must cover one head turn only, so that variety and fill differ"
        );
        assert_eq!(
            progress.diversity_percent, review.diversity_percent,
            "capture screen and review screen disagree under the same label"
        );
    }

    /// The end-to-end counterpart of `observation.rs`'s sweep: every guidance
    /// variant must be reachable through a real capture session, not just
    /// through a hand-built observation. Before task 3.5 only three were —
    /// `compute_progress` copied one three-valued label into four observation
    /// fields, so `quality_percent` could only be 20, 50 or 85.
    #[test]
    fn every_guidance_variant_is_reachable_through_a_real_session() {
        use namtor_recog::FrameMetrics;

        let good = FrameMetrics {
            detection_confidence: 0.95,
            blur: 0.9,
            illumination: 1.0,
            yaw_deg: 2.0,
            roll_deg: 2.0,
            face_fraction: 0.20,
            landmark_spread: 0.40,
            saturated_fraction: 0.0,
        };
        let cases: [(FrameMetrics, Guidance); 9] = [
            (
                FrameMetrics {
                    detection_confidence: 0.10,
                    ..good
                },
                Guidance::Centering,
            ),
            (
                FrameMetrics {
                    landmark_spread: 0.0,
                    ..good
                },
                Guidance::InsufficientPose,
            ),
            (
                FrameMetrics {
                    face_fraction: 0.02,
                    ..good
                },
                Guidance::MoveCloser,
            ),
            (
                FrameMetrics {
                    face_fraction: 0.60,
                    ..good
                },
                Guidance::MoveBack,
            ),
            (
                FrameMetrics {
                    illumination: 0.05,
                    ..good
                },
                Guidance::BetterLighting,
            ),
            (FrameMetrics { blur: 0.1, ..good }, Guidance::HoldStill),
            // Past the range of head turns enrollment asks for (25° was in
            // here until issue #61, and is inside that range).
            (
                FrameMetrics {
                    yaw_deg: 40.0,
                    ..good
                },
                Guidance::FaceFront,
            ),
            (good, Guidance::LookingGood),
            (
                FrameMetrics {
                    detection_confidence: 0.60,
                    blur: 0.50,
                    illumination: 0.60,
                    ..good
                },
                Guidance::Capturing,
            ),
        ];

        let mut seen = std::collections::HashSet::new();
        for (metrics, expected) in cases {
            let frames: Vec<Frame> = (0..4).map(|i| grey_frame(120 + i)).collect();
            let mut capture = EnrollmentCapture::new(
                1000,
                1000,
                ":1.42".into(),
                "alice".into(),
                Some(Box::new(MockSource::finite(frames))),
                Some(Box::new(MockEmbedSource::with_metrics(8, metrics))),
                16,
            );
            capture.pump_until_exhausted().expect("pump");
            let snap = capture.snapshot();
            let progress = compute_progress(&snap, &capture);
            assert_eq!(
                progress.guidance, expected,
                "metrics {metrics:?} produced {:?}",
                progress.guidance
            );
            seen.insert(progress.guidance);
        }
        assert_eq!(seen.len(), 9, "unreachable variants; saw {seen:?}");
    }

    /// `quality_percent` used to be one of exactly three values because the
    /// weights sum to 1.0 and every weighted field carried the same scalar.
    #[test]
    fn quality_percent_is_no_longer_three_valued() {
        use namtor_recog::FrameMetrics;
        let mut values = std::collections::HashSet::new();
        for step in 0..8u32 {
            let ratio = step as f32 / 8.0;
            let metrics = FrameMetrics {
                detection_confidence: 0.95,
                blur: ratio,
                illumination: 0.5 + ratio * 0.5,
                yaw_deg: 0.0,
                roll_deg: 0.0,
                face_fraction: 0.20,
                landmark_spread: 0.40,
                saturated_fraction: 0.0,
            };
            let frames: Vec<Frame> = (0..3).map(|i| grey_frame(120 + i)).collect();
            let mut capture = EnrollmentCapture::new(
                1000,
                1000,
                ":1.42".into(),
                "alice".into(),
                Some(Box::new(MockSource::finite(frames))),
                Some(Box::new(MockEmbedSource::with_metrics(8, metrics))),
                16,
            );
            capture.pump_until_exhausted().expect("pump");
            let snap = capture.snapshot();
            values.insert(compute_progress(&snap, &capture).quality_percent);
        }
        assert!(
            values.len() >= 6,
            "quality collapsed to {} distinct values: {values:?}",
            values.len()
        );
    }

    /// Review finding F8, end to end: a detection whose landmarks collapsed
    /// reports yaw 0.0 and roll 0.0, which is byte-for-byte a perfect frontal
    /// pose. It must never be advertised to the user as a good frame.
    #[test]
    fn a_degenerate_detection_is_never_reported_as_looking_good() {
        use namtor_recog::FrameMetrics;
        let metrics = FrameMetrics {
            detection_confidence: 0.99,
            blur: 1.0,
            illumination: 1.0,
            yaw_deg: 0.0,
            roll_deg: 0.0,
            face_fraction: 0.20,
            landmark_spread: 0.0,
            saturated_fraction: 0.0,
        };
        let frames: Vec<Frame> = (0..4).map(|i| grey_frame(120 + i)).collect();
        let mut capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(MockSource::finite(frames))),
            Some(Box::new(MockEmbedSource::with_metrics(8, metrics))),
            16,
        );
        capture.pump_until_exhausted().expect("pump");
        let snap = capture.snapshot();
        let progress = compute_progress(&snap, &capture);
        assert_ne!(progress.guidance, Guidance::LookingGood);
        assert_eq!(progress.guidance, Guidance::InsufficientPose);

        // The review screen, which aggregates the retained candidates, must
        // agree — it builds its observation from the same mapping.
        capture.stop().expect("stop");
        let review = capture.review_snapshot().expect("review");
        assert_eq!(review.guidance, "insufficient_pose");
    }

    /// Poll `condition` until it holds or `timeout` passes.
    fn eventually(timeout: Duration, condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    /// Issue #47: the service answers the session's owner from the handle,
    /// while the worker thread owns the capture. What the handle shows has to
    /// follow the capture: a picture while it captures, none once it stops.
    #[test]
    fn the_handle_shows_the_preview_only_while_the_worker_captures() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 0, 100);
        let (mut handle, rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));

        assert!(
            eventually(Duration::from_secs(2), || handle.latest_preview().is_some()),
            "a capturing worker must offer a preview"
        );
        let preview = handle.latest_preview().expect("preview");
        assert_eq!((preview.width, preview.height), (8, 8));

        handle.send_command(WorkerCommand::Stop).unwrap();
        let stopped = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(2),
        );
        assert!(stopped.is_some(), "the worker must stop");
        assert_eq!(handle.latest_preview(), None, "stopped: nothing to show");

        handle.send_command(WorkerCommand::Resume).unwrap();
        assert!(
            eventually(Duration::from_secs(2), || handle.latest_preview().is_some()),
            "capturing again, so there is a picture again"
        );

        handle.send_command(WorkerCommand::Cancel).unwrap();
        assert!(handle.join(Duration::from_secs(2)), "worker exited");
        assert_eq!(handle.latest_preview(), None, "cancelled: nothing left");
    }

    /// A camera that delivers one frame each time the test says so, and fails
    /// on the second.
    struct FailsOnSecondFrame {
        go: std::sync::mpsc::Receiver<()>,
        served: usize,
    }
    impl CaptureSource for FailsOnSecondFrame {
        fn caps(&self) -> SourceCaps {
            SourceCaps {
                spectrum: Spectrum::Ir,
                format: PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            // Bounded, so that a test which fails early does not leave the
            // worker blocked here with the handle waiting to join it.
            if self.go.recv_timeout(Duration::from_secs(3)).is_err() {
                return Ok(None);
            }
            if self.served == 1 {
                return Err(CaptureError::Device("mock source error".into()));
            }
            self.served += 1;
            Ok(Some(grey_frame(120)))
        }
        fn stop(&mut self) {}
    }

    /// The worker cancels the capture when the camera fails. The frame from
    /// before the failure must not stay behind in the handle.
    #[test]
    fn a_worker_that_fails_leaves_no_preview_behind() {
        let (go, source_go) = std::sync::mpsc::channel();
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(FailsOnSecondFrame {
                go: source_go,
                served: 0,
            })),
            Some(Box::new(MockEmbedSource::new(8))),
            100,
        );
        let (mut handle, _rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));

        go.send(()).unwrap();
        assert!(
            eventually(Duration::from_secs(2), || handle.latest_preview().is_some()),
            "the first frame is shown"
        );

        go.send(()).unwrap();
        assert!(handle.join(Duration::from_secs(2)), "worker exited");
        assert_eq!(handle.latest_preview(), None);
    }

    // ---- A capture nobody is watching (issue #57) ----

    /// A camera that never runs out. It says whether it is streaming and how
    /// many frames it has handed over, and every frame takes `step` of the
    /// worker's clock.
    struct EndlessSource {
        streaming: Arc<std::sync::atomic::AtomicBool>,
        served: Arc<std::sync::atomic::AtomicUsize>,
        clock: Arc<Mutex<Instant>>,
        step: Duration,
        /// Called with the number of each frame as it is handed over: where
        /// a test plays the owner who looks, or does not.
        on_frame: OnFrame,
    }
    type OnFrame = Arc<Mutex<Box<dyn FnMut(usize) + Send>>>;
    impl CaptureSource for EndlessSource {
        fn caps(&self) -> SourceCaps {
            SourceCaps {
                spectrum: Spectrum::Ir,
                format: PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            self.streaming
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            if !self.streaming.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CaptureError::NotStarted);
            }
            *lock(&self.clock) += self.step;
            let n = self
                .served
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            (*lock(&self.on_frame))(n);
            // Real time passes too, so that a test can get a word in.
            thread::sleep(Duration::from_micros(200));
            Ok(Some(grey_frame(110 + (n % 20) as u8)))
        }
        fn stop(&mut self) {
            self.streaming
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// What a test can see of an [`EndlessSource`] from outside the worker.
    struct Camera {
        streaming: Arc<std::sync::atomic::AtomicBool>,
        served: Arc<std::sync::atomic::AtomicUsize>,
        on_frame: OnFrame,
    }
    impl Camera {
        /// Have `hook` called with the number of every frame from now on.
        fn on_frame(&self, hook: impl FnMut(usize) + Send + 'static) {
            *lock(&self.on_frame) = Box::new(hook);
        }
        fn is_streaming(&self) -> bool {
            self.streaming.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn served(&self) -> usize {
            self.served.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A session on a camera that never runs out, a tenth of a second of the
    /// worker's clock per frame.
    fn endless_capture(clock: &MockWorkerClock) -> (EnrollmentCapture, Camera) {
        let camera = Camera {
            streaming: Arc::default(),
            served: Arc::default(),
            on_frame: Arc::new(Mutex::new(Box::new(|_| {}))),
        };
        let source = EndlessSource {
            streaming: Arc::clone(&camera.streaming),
            served: Arc::clone(&camera.served),
            clock: clock.shared_instant(),
            step: Duration::from_millis(100),
            on_frame: Arc::clone(&camera.on_frame),
        };
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(source)),
            Some(Box::new(MockEmbedSource::new(8))),
            100,
        );
        (capture, camera)
    }

    /// The owner decided that a measurement has no time limit. A scan that
    /// nobody is watching is not a measurement: it used to pull frames, and
    /// keep camera and emitter on, until somebody said stop.
    #[test]
    fn a_capture_nobody_watches_stops_itself() {
        let clock = MockWorkerClock::new(Instant::now());
        let (capture, camera) = endless_capture(&clock);
        let (mut handle, rx) = spawn_worker(capture, clock);

        // Nobody asks for progress or for a frame.
        assert!(
            eventually(Duration::from_secs(5), || camera.served() > 0
                && !camera.is_streaming()),
            "still capturing after {} frames that nobody looked at",
            camera.served()
        );
        assert_eq!(handle.latest_preview(), None, "and nothing left to show");

        // Stopped, not ended: what was gathered is there to be reviewed.
        handle.send_command(WorkerCommand::Review).unwrap();
        let review = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(2),
        );
        match review {
            Some(WorkerEvent::ReviewReady(review)) => assert!(review.frames_accepted > 0),
            other => panic!("expected a review of the stopped scan, got {other:?}"),
        }
        assert_eq!(handle.status().phase(), CapturePhase::Stopped);
        assert!(!handle.status().has_exited(), "stopped, not ended");
        handle.shutdown_and_join();
    }

    /// How many frames of [`endless_capture`] the limit comes to.
    const FRAMES_PER_LIMIT: usize = (UNWATCHED_LIMIT.as_millis() / 100) as usize;

    /// The limit is on not being watched, not on the scan: a capture whose
    /// owner keeps looking runs for as long as they look, and stops one
    /// limit after they last did.
    #[test]
    fn a_capture_that_is_watched_goes_on_for_as_long_as_it_is_watched() {
        // Looked at once a second for six limits, and then not again.
        let last_look = 6 * FRAMES_PER_LIMIT;

        let clock = MockWorkerClock::new(Instant::now());
        let (capture, camera) = endless_capture(&clock);
        let (mut handle, _rx) = spawn_worker(capture, clock);
        let status = handle.status();
        camera.on_frame(move |n| {
            if n % 10 == 0 && n <= last_look {
                status.note_watched();
            }
        });

        assert!(
            eventually(Duration::from_secs(10), || camera.served() > last_look
                && !camera.is_streaming()),
            "an unwatched capture goes on: {} frames",
            camera.served()
        );
        let served = camera.served();
        assert!(
            served >= last_look + FRAMES_PER_LIMIT - 2,
            "stopped after {served} frames, before a limit had passed since frame {last_look}"
        );
        assert!(
            served <= last_look + FRAMES_PER_LIMIT + 2,
            "went on for {served} frames, well past a limit after frame {last_look}"
        );
        handle.shutdown_and_join();
    }

    /// A capture that was stopped for being unwatched is taken up again
    /// when its owner asks, and the asking is a look.
    #[test]
    fn a_capture_stopped_for_being_unwatched_can_be_resumed() {
        let clock = MockWorkerClock::new(Instant::now());
        let (capture, camera) = endless_capture(&clock);
        let (mut handle, rx) = spawn_worker(capture, clock.clone());
        assert!(
            eventually(Duration::from_secs(5), || camera.served() > 0
                && !camera.is_streaming()),
            "an unwatched capture stops"
        );
        let stopped_at = camera.served();
        // It stays stopped for a good while before its owner comes back.
        clock.advance(UNWATCHED_LIMIT * 3);

        handle.send_command(WorkerCommand::Resume).unwrap();
        let resumed = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::Resumed),
            Duration::from_secs(2),
        );
        assert!(resumed.is_some(), "resuming is answered");

        // Nobody looks after that either, so it stops again: one limit
        // later, not at once.
        assert!(
            eventually(Duration::from_secs(5), || camera.served() > stopped_at
                && !camera.is_streaming()),
            "it captured again and stopped again"
        );
        let more = camera.served() - stopped_at;
        assert!(
            more >= FRAMES_PER_LIMIT - 2,
            "only {more} frames after resuming: the request was not counted as a look"
        );
        handle.shutdown_and_join();
    }

    /// A stopped session gives the camera up (issue #59), so a resume can
    /// find it taken by an authentication. The worker answers that as what
    /// it is, not as one more refusal, and the session waits, stopped, for
    /// the command to be given again.
    #[test]
    fn a_resume_that_finds_the_camera_busy_is_answered_as_busy_and_can_be_given_again() {
        struct Contended {
            busy: Arc<std::sync::atomic::AtomicBool>,
            started: bool,
        }
        impl CaptureSource for Contended {
            fn caps(&self) -> SourceCaps {
                SourceCaps {
                    spectrum: Spectrum::Ir,
                    format: PixFmt::Grey8,
                    width: 8,
                    height: 8,
                    fps: 30,
                    has_metadata: false,
                }
            }
            fn start(&mut self) -> Result<(), CaptureError> {
                if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(CaptureError::Busy(
                        "in use by another program (V4L2 VIDIOC_REQBUFS returned EBUSY)".into(),
                    ));
                }
                self.started = true;
                Ok(())
            }
            fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
                if !self.started {
                    return Err(CaptureError::NotStarted);
                }
                thread::sleep(Duration::from_millis(1));
                Ok(Some(grey_frame(120)))
            }
            fn stop(&mut self) {
                self.started = false;
            }
        }

        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(Contended {
                busy: Arc::clone(&busy),
                started: true,
            })),
            Some(Box::new(MockEmbedSource::new(8))),
            16,
        );
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_never_unwatched(capture, clock);
        handle.send_command(WorkerCommand::Stop).unwrap();
        let stopped = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(2),
        );
        assert!(stopped.is_some(), "precondition: the scan is stopped");

        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.send_command(WorkerCommand::Resume).unwrap();
        let answer = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::CameraBusy(_) | WorkerEvent::Refused(_)),
            Duration::from_secs(2),
        );
        assert!(
            matches!(answer, Some(WorkerEvent::CameraBusy(ref detail)) if detail.contains("EBUSY")),
            "a busy camera must be answered as busy, got {answer:?}"
        );
        assert_eq!(
            handle.status().phase(),
            CapturePhase::Stopped,
            "the session is as it was"
        );

        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        handle.send_command(WorkerCommand::Resume).unwrap();
        let resumed = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::Resumed),
            Duration::from_secs(2),
        );
        assert!(resumed.is_some(), "and resumes once the camera is free");
        handle.shutdown_and_join();
    }

    /// Asking a capture that is running to resume is not an error: its
    /// owner may not know that it never stopped.
    #[test]
    fn resuming_a_capture_that_is_running_is_answered_and_changes_nothing() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 0, 100);
        let (mut handle, rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));

        handle.send_command(WorkerCommand::Resume).unwrap();
        let answer = wait_for_matching(
            &rx,
            |e| !matches!(e, WorkerEvent::Progress(_)),
            Duration::from_secs(2),
        );

        assert!(matches!(answer, Some(WorkerEvent::Resumed)), "{answer:?}");
        assert_eq!(handle.status().phase(), CapturePhase::Capturing);
        handle.shutdown_and_join();
    }

    // ---- Commands and their answers ----

    /// Issue #53: handing over the templates does not end the session. If
    /// the store then refuses them, the scan is still there.
    #[test]
    fn committing_leaves_the_worker_running_and_the_scan_as_it_was() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 10000, 100);
        let (mut handle, rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));
        thread::sleep(Duration::from_millis(50));
        handle.send_command(WorkerCommand::Stop).unwrap();
        let stopped = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(2),
        );
        let Some(WorkerEvent::ReviewReady(before)) = stopped else {
            panic!("expected ReviewReady, got {stopped:?}");
        };

        let mut handed_over = Vec::new();
        for _ in 0..2 {
            handle.send_command(WorkerCommand::Commit).unwrap();
            match wait_for_non_progress(&rx, Duration::from_secs(2)) {
                Some(WorkerEvent::Committed(templates)) => {
                    assert!(!templates.is_empty(), "templates produced");
                    handed_over.push(templates.len());
                }
                other => panic!("expected Committed, got {other:?}"),
            }
        }
        assert_eq!(handed_over[0], handed_over[1], "the same scan both times");

        assert!(!handle.status().has_exited(), "the worker is still there");
        assert_eq!(handle.status().phase(), CapturePhase::Stopped);
        handle.send_command(WorkerCommand::Review).unwrap();
        match wait_for_non_progress(&rx, Duration::from_secs(2)) {
            Some(WorkerEvent::ReviewReady(after)) => assert_eq!(after, before),
            other => panic!("expected ReviewReady, got {other:?}"),
        }
        assert!(handle.shutdown_and_join());
    }

    /// A command that cannot be carried out is refused, and the worker goes
    /// on. It used to answer with the event that also means "the capture
    /// has failed", and whoever read it ended the session.
    #[test]
    fn a_command_that_cannot_be_carried_out_is_refused_and_the_worker_goes_on() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 0, 100);
        let (mut handle, rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));

        // Capturing: there is nothing to save or to review yet.
        for cmd in [WorkerCommand::Commit, WorkerCommand::Review] {
            handle.send_command(cmd).unwrap();
            let answer = wait_for_non_progress(&rx, Duration::from_secs(2));
            assert!(
                matches!(answer, Some(WorkerEvent::Refused(_))),
                "{cmd:?}: {answer:?}"
            );
        }
        assert!(!handle.status().has_exited());
        assert_eq!(handle.status().phase(), CapturePhase::Capturing);

        handle.send_command(WorkerCommand::Stop).unwrap();
        let answer = wait_for_non_progress(&rx, Duration::from_secs(2));
        assert!(
            matches!(answer, Some(WorkerEvent::ReviewReady(_))),
            "{answer:?}"
        );
        handle.shutdown_and_join();
    }

    /// The phase a command left the capture in can be read by the time its
    /// answer can.
    #[test]
    fn the_status_shows_the_phase_each_answer_goes_with() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 0, 100);
        let (mut handle, rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));
        let status = handle.status();
        assert_eq!(status.phase(), CapturePhase::Capturing);

        for _ in 0..20 {
            handle.send_command(WorkerCommand::Stop).unwrap();
            let stopped = wait_for_matching(
                &rx,
                |e| matches!(e, WorkerEvent::ReviewReady(_)),
                Duration::from_secs(2),
            );
            assert!(stopped.is_some());
            assert_eq!(status.phase(), CapturePhase::Stopped);

            handle.send_command(WorkerCommand::Resume).unwrap();
            let resumed = wait_for_matching(
                &rx,
                |e| matches!(e, WorkerEvent::Resumed),
                Duration::from_secs(2),
            );
            assert!(resumed.is_some());
            assert_eq!(status.phase(), CapturePhase::Capturing);
        }
        handle.shutdown_and_join();
    }

    /// Issue #62: whoever holds a session has to be able to see that its
    /// worker is gone, without sending it something to find out.
    #[test]
    fn the_status_says_when_the_worker_has_ended() {
        // Ended by its owner.
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 0, 100);
        let (mut handle, _rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));
        let status = handle.status();
        assert!(!status.has_exited());
        handle.send_command(WorkerCommand::Cancel).unwrap();
        assert!(handle.join(Duration::from_secs(2)));
        assert!(status.has_exited());
        assert_eq!(
            handle.send_command(WorkerCommand::Review),
            Err(SendError::Exited)
        );

        // Ended by a camera that failed.
        let source = MockSource::finite(vec![grey_frame(120); 5]).error_after_n(3);
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(source)),
            Some(Box::new(MockEmbedSource::new(8))),
            100,
        );
        let (handle, _rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));
        let status = handle.status();
        assert!(
            eventually(Duration::from_secs(2), || status.has_exited()),
            "a worker whose camera failed has ended"
        );
        assert_eq!(status.phase(), CapturePhase::Cancelled);
    }

    /// A camera that hands over no frame until the test says so.
    struct StuckSource {
        release: std::sync::mpsc::Receiver<()>,
    }
    impl CaptureSource for StuckSource {
        fn caps(&self) -> SourceCaps {
            SourceCaps {
                spectrum: Spectrum::Ir,
                format: PixFmt::Grey8,
                width: 8,
                height: 8,
                fps: 30,
                has_metadata: false,
            }
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            // Bounded, so that a test which fails early does not leave the
            // worker blocked here for ever.
            let _ = self.release.recv_timeout(Duration::from_secs(10));
            Ok(None)
        }
        fn stop(&mut self) {}
    }

    /// Commands go to a worker from the thread that answers every D-Bus
    /// client. One that is stuck in the camera must not be able to hold
    /// that thread: a command it has no room for is refused, at once.
    #[test]
    fn a_worker_stuck_in_the_camera_does_not_block_whoever_sends_it_commands() {
        let (release, stuck) = std::sync::mpsc::channel();
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(StuckSource { release: stuck })),
            Some(Box::new(MockEmbedSource::new(8))),
            100,
        );
        let (handle, _rx) = spawn_worker(capture, MockWorkerClock::new(Instant::now()));
        // Let the worker get into the camera.
        thread::sleep(Duration::from_millis(50));

        let (done_tx, done) = std::sync::mpsc::channel();
        let sending = thread::spawn(move || {
            let mut answers = Vec::new();
            for _ in 0..CMD_CHANNEL_CAP + 4 {
                answers.push(handle.send_command(WorkerCommand::Review));
            }
            let _ = done_tx.send(answers);
            handle
        });
        let answers = done.recv_timeout(Duration::from_secs(2));

        release.send(()).expect("the camera is waiting");
        let mut handle = sending.join().expect("the sending thread");
        let answers = answers.expect("sending must not wait for a stuck worker");
        assert!(
            answers[..CMD_CHANNEL_CAP].iter().all(|a| a.is_ok()),
            "{answers:?}"
        );
        assert!(
            answers[CMD_CHANNEL_CAP..]
                .iter()
                .all(|a| *a == Err(SendError::Backlog)),
            "{answers:?}"
        );
        assert!(handle.shutdown_and_join());
    }

    #[test]
    fn worker_pumps_frames_and_emits_progress() {
        let frames: Vec<Frame> = (0..30).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture(frames, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        let events = collect_events(&rx, Duration::from_secs(2));
        assert!(count_progress(&events) >= 1, "at least one progress event");
        assert!(
            events.iter().any(|e| matches!(e, WorkerEvent::Exhausted)),
            "exhausted after finite source"
        );
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_stop_emits_review_ready() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 10000, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        thread::sleep(Duration::from_millis(50));
        handle.send_command(WorkerCommand::Stop).unwrap();
        let event = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(2),
        );
        match &event {
            Some(WorkerEvent::ReviewReady(review)) => assert!(review.frames_accepted > 0),
            other => panic!("expected ReviewReady, got {other:?}"),
        }
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_resume_continues_capture() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(110 + i)).collect();
        let clock = MockWorkerClock::new(Instant::now());
        let src = MockSource::circular(frames, 10000).with_clock(&clock, Duration::from_millis(50));
        let embed = Box::new(MockEmbedSource::new(8));
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(src)),
            Some(embed),
            100,
        );
        let (mut handle, rx) = spawn_never_unwatched(capture, clock.clone());
        thread::sleep(Duration::from_millis(50));
        handle.send_command(WorkerCommand::Stop).unwrap();
        let _ = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(1),
        );
        handle.send_command(WorkerCommand::Resume).unwrap();
        let events = collect_events(&rx, Duration::from_millis(300));
        assert!(
            events.iter().any(|e| matches!(e, WorkerEvent::Progress(_))),
            "progress resumed"
        );
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_commit_emits_templates() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 10000, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        thread::sleep(Duration::from_millis(50));
        handle.send_command(WorkerCommand::Stop).unwrap();
        let _ = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::ReviewReady(_)),
            Duration::from_secs(1),
        );
        handle.send_command(WorkerCommand::Commit).unwrap();
        let event = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::Committed(_)),
            Duration::from_secs(2),
        );
        match &event {
            Some(WorkerEvent::Committed(t)) => assert!(!t.is_empty(), "templates produced"),
            other => panic!("expected Committed, got {other:?}"),
        }
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_cancel_emits_cancelled_and_zeroizes() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 10000, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        thread::sleep(Duration::from_millis(50));
        handle.send_command(WorkerCommand::Cancel).unwrap();
        let event = wait_for_matching(
            &rx,
            |e| matches!(e, WorkerEvent::Cancelled),
            Duration::from_secs(2),
        );
        assert!(
            matches!(event, Some(WorkerEvent::Cancelled)),
            "expected Cancelled, got {event:?}"
        );
        assert!(handle.join(Duration::from_secs(2)), "worker exited");
    }

    #[test]
    fn worker_shutdown_joins_cleanly() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture_circular(frames, 1000, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, _rx) = spawn_worker(capture, clock);
        thread::sleep(Duration::from_millis(50));
        assert!(handle.shutdown_and_join(), "thread exited within timeout");
    }

    #[test]
    fn worker_source_exhausted_emits_exhausted() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let capture = make_capture(frames, 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        let event = wait_for_non_progress(&rx, Duration::from_secs(2));
        assert!(
            matches!(event, Some(WorkerEvent::Exhausted)),
            "expected Exhausted, got {event:?}"
        );
        handle.send_command(WorkerCommand::Stop).unwrap();
        let event2 = wait_for_non_progress(&rx, Duration::from_secs(1));
        assert!(
            matches!(event2, Some(WorkerEvent::ReviewReady(_))),
            "ReviewReady post-exhaustion"
        );
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_source_error_emits_error_and_cancels() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(110 + i)).collect();
        let src = MockSource::finite(frames).error_after_n(3);
        let embed = Box::new(MockEmbedSource::new(8));
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(src)),
            Some(embed),
            100,
        );
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        let event = wait_for_non_progress(&rx, Duration::from_secs(2));
        match &event {
            Some(WorkerEvent::Error(msg)) => assert!(
                msg.contains("mock") || msg.contains("capture"),
                "error msg: {msg}"
            ),
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(
            handle.join(Duration::from_secs(2)),
            "worker exited after error"
        );
    }

    #[test]
    fn worker_stress_10000_frames_constant_memory() {
        let frames: Vec<Frame> = (0..10).map(|i| grey_frame(110 + i)).collect();
        let clock = MockWorkerClock::new(Instant::now());
        let src = MockSource::circular(frames, 10_000).with_clock(&clock, Duration::from_millis(1));
        let embed = Box::new(MockEmbedSource::new(8));
        let capture = EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(src)),
            Some(embed),
            100,
        );
        let (mut handle, rx) = spawn_never_unwatched(capture, clock);
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(e) = rx.recv_timeout(Duration::from_millis(100)) {
                events.push(e);
                if matches!(events.last(), Some(WorkerEvent::Exhausted)) {
                    break;
                }
            }
        }
        let progress_count = count_progress(&events);
        assert!(
            progress_count < 100,
            "throttled: {progress_count} < 100, NOT 10000"
        );
        assert!(progress_count >= 1, "at least one immediate progress");
        assert!(events.len() <= 42, "total bounded: {} <= 42", events.len());
        handle.shutdown_and_join();
    }

    #[test]
    fn worker_one_session_per_uid() {
        let frames: Vec<Frame> = (0..5).map(|i| grey_frame(110 + i)).collect();
        let mut registry = WorkerRegistry::new();
        let clock = MockWorkerClock::new(Instant::now());
        let capture1 = make_capture_circular(frames.clone(), 100, 100);
        let _rx1 = registry.start(1000, capture1, clock.clone()).unwrap();
        let capture2 = make_capture_circular(frames, 100, 100);
        let err = registry.start(1000, capture2, clock).unwrap_err();
        assert!(
            matches!(err, ApiError::SessionBusy(1000)),
            "second start rejected: {err:?}"
        );
        registry.shutdown_all();
    }

    #[test]
    fn worker_blocked_source_does_not_deadlock() {
        // Source that returns Ok(None) immediately (no frames) - worker should
        // emit Exhausted and not deadlock on shutdown.
        let capture = make_capture(vec![], 100);
        let clock = MockWorkerClock::new(Instant::now());
        let (mut handle, rx) = spawn_worker(capture, clock);
        let event = wait_for_event(&rx, Duration::from_secs(2));
        assert!(
            matches!(event, Some(WorkerEvent::Exhausted)),
            "immediate exhaustion"
        );
        assert!(handle.shutdown_and_join(), "clean shutdown, no deadlock");
    }

    #[test]
    fn worker_progress_throttle_250ms() {
        // Mock clock advances 100ms per frame. Throttle at 250ms means
        // a progress event every 3 frames (300ms >= 250ms), not every frame.
        let frames: Vec<Frame> = (0..30).map(|i| grey_frame(110 + i)).collect();
        let clock = MockWorkerClock::new(Instant::now());
        let capture =
            make_capture_with_clock_helper(frames, &clock, Duration::from_millis(100), 100);
        let (mut handle, rx) = spawn_never_unwatched(capture, clock);
        let events = collect_events(&rx, Duration::from_secs(2));
        let progress_count = count_progress(&events);
        // 30 frames × 100ms = 3000ms virtual time. Throttle at 250ms.
        // Immediate on first frame (frame 1, t=100ms).
        // Next emit when elapsed >= 250ms: t=100+300=400ms (frame 4), etc.
        // So emits at frames 1, 4, 7, 10, 13, 16, 19, 22, 25, 28 → 10 events.
        // Plus 1 Exhausted terminal. Total progress = 10.
        assert!(
            progress_count <= 15,
            "throttled to ~10, got {progress_count}"
        );
        assert!(
            progress_count >= 5,
            "at least 5 progress events over 30 frames, got {progress_count}"
        );
        handle.shutdown_and_join();
    }

    fn make_capture_with_clock_helper(
        frames: Vec<Frame>,
        clock: &MockWorkerClock,
        interval: Duration,
        max_reservoir: usize,
    ) -> EnrollmentCapture {
        let src = MockSource::finite(frames).with_clock(clock, interval);
        let embed = Box::new(MockEmbedSource::new(8));
        EnrollmentCapture::new(
            1000,
            1000,
            ":1.42".into(),
            "alice".into(),
            Some(Box::new(src)),
            Some(embed),
            max_reservoir,
        )
    }
}
