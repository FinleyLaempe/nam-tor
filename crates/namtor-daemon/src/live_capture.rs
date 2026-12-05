// SPDX-License-Identifier: GPL-3.0-only

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::daemon::CaptureFactory;
use crate::emitter_cycle::{
    CycleAction, CyclePhase, EmitterCycle, DEFAULT_COOLDOWN_MS, DEFAULT_IDLE_OFF_MS,
};
use crate::lifecycle::{Clock, SystemClock};
use crate::DaemonError;
use namtor_camera::always_on::ProtectionLevel;
use namtor_camera::emitter_ctrl::{ApplyOutcome, EmitterController, EnvConsent};
use namtor_camera::emitter_state::EmitterState;
use namtor_camera::hotplug::{DeviceEvent, HotplugState};
use namtor_camera::inventory::{
    select_camera_from_inventory, CameraInventory, DiscoveredCamera, SysfsInventory,
};
use namtor_camera::resume::{ReconcileOutcome, Reconciler, SleepEvent};
use namtor_camera::watchdog::force_off_lib;
use namtor_capture::ir_uvc::IrUvc;
use namtor_capture::source::{CaptureError, CaptureSource};
use namtor_hwdb::quirks::{EmitterCfg, LifecycleCfg};
use namtor_uvc::probe::{SafeXu, XuTransport};

/// Keeps "another program has the camera" typed on its way out of the
/// capture layer. Everything else flattens to [`DaemonError::Capture`].
fn capture_err(e: namtor_capture::source::CaptureError) -> crate::DaemonError {
    match e {
        namtor_capture::source::CaptureError::Busy(detail) => {
            crate::DaemonError::CameraBusy(detail)
        }
        other => crate::DaemonError::Capture(other.to_string()),
    }
}

pub fn factory_with_configured(configured: Option<String>) -> CaptureFactory {
    factory_with_inventory(Box::new(SysfsInventory::default()), configured, None)
}

pub fn factory_with_inventory(
    inventory: Box<dyn CameraInventory + Send>,
    configured: Option<String>,
    enrolled: Option<String>,
) -> CaptureFactory {
    factory_with_inventory_at(
        inventory,
        configured,
        enrolled,
        PathBuf::from(namtor_camera::emitter_state::DEFAULT_PATH),
    )
}

/// As [`factory_with_inventory`], with the emitter-state record written to an
/// explicit path.
///
/// The path is a parameter rather than an environment variable on purpose.
/// An env override would let anything able to set the daemon's environment
/// redirect the record, so `ExecStopPost=/usr/bin/namtor emitter-off` would
/// find nothing at the default path, take its "nothing was armed" branch and
/// exit 0 — silently disarming the SIGKILL backstop. That is the same threat
/// model that removed `NAMTOR_GROUP_FILE` from this daemon, and it gets the
/// same answer.
pub fn factory_with_inventory_at(
    inventory: Box<dyn CameraInventory + Send>,
    configured: Option<String>,
    enrolled: Option<String>,
    state_path: PathBuf,
) -> CaptureFactory {
    Box::new(move || {
        let cameras = inventory.enumerate().map_err(crate::DaemonError::Capture)?;
        let selected =
            select_camera_from_inventory(&cameras, configured.as_deref(), enrolled.as_deref())
                .ok_or_else(|| {
                    crate::DaemonError::Capture("no IR camera found via topology selection".into())
                })?;
        open_selected_camera(&selected.camera, &state_path)
    })
}

fn open_selected_camera(
    cam: &DiscoveredCamera,
    state_path: &Path,
) -> Result<Box<dyn CaptureSource>, crate::DaemonError> {
    let dev = &cam.ir_node.dev_path;
    let meta_dev = cam.metadata_node.as_ref().map(|n| &n.dev_path);

    let emitter_cfg = cam.quirks_entry.as_ref().map(|e| &e.emitter);
    let caps = namtor_capture::source::SourceCaps {
        spectrum: namtor_capture::source::Spectrum::Ir,
        format: namtor_capture::frame::PixFmt::Grey8,
        width: cam.width,
        height: cam.height,
        fps: cam.fps,
        has_metadata: meta_dev.is_some(),
    };
    let source = open_capture(
        dev,
        || {
            namtor_capture::ir_uvc::V4l2IrStream::open(
                dev,
                meta_dev.map(|p| p.as_path()),
                cam.width,
                cam.height,
            )
        },
        caps,
        || activate_emitter(dev, emitter_cfg, state_path),
        emitter_cfg,
    )?;
    Ok(Box::new(source) as Box<dyn CaptureSource>)
}

/// Opens a capture in three steps: take the camera, light the emitter, start
/// the stream (issue #59).
///
/// **Take first**, because the emitter control is the device's and not the
/// opener's. A camera streams for one holder at a time, and the driver says
/// so (EBUSY) when the format is set or the buffers are requested: the open
/// and the take. Arming writes the control, off and then on, and the guard
/// writes it off again when it is dropped. An open that armed before it had
/// the camera, and was then refused it, had switched off the emitter of
/// whoever did hold the camera, whose own guard went on believing it lit.
/// So nothing is written until the buffers are this opener's, and from then
/// on nobody else can be streaming.
///
/// **Light before the stream starts**, because a control write on a running
/// stream costs the reference camera a blackout of about 390 ms and leaves
/// the ring full of frames from before the turn-on. Written first, the
/// control is in place when the first frame is exposed: no frame of this
/// stream predates it, and there is nothing to drain.
///
/// A stream that then will not start (no bandwidth, the device gone) has
/// left the emitter lit with nobody to read under it: it is forced off again
/// and the camera given back before the failure is reported. That is a write
/// to a camera nobody else holds. `dev` is for the log only.
fn open_capture<S, T>(
    dev: &Path,
    open_stream: impl FnOnce() -> Result<S, namtor_capture::source::CaptureError>,
    caps: namtor_capture::source::SourceCaps,
    arm: impl FnOnce() -> Result<EmitterGuard<T>, EmitterOpenError>,
    emitter_cfg: Option<&EmitterCfg>,
) -> Result<EmitterSource<S, namtor_capture::ir_uvc::ParityPolicy, T>, crate::DaemonError>
where
    S: namtor_capture::ir_uvc::Streamer,
    T: XuTransport + Send + 'static,
{
    let streamer = open_stream().map_err(capture_err)?;
    let mut source =
        namtor_capture::ir_uvc::IrUvc::new(streamer, namtor_capture::ir_uvc::ParityPolicy, caps);
    source.take().map_err(capture_err)?;

    let emitter = match arm() {
        Ok(guard) => guard,
        // N2: the watchdog is what darkens the emitter when no frame pull
        // ever comes (the 30 s warm window, a blocked pull). A capture that
        // opened without it would degrade to exactly the pre-watchdog
        // behaviour, invisibly — fail the open instead of swallowing it.
        Err(EmitterOpenError::Watchdog(e)) => {
            tracing::warn!(
                error = %e,
                dev = %dev.display(),
                "emitter watchdog unavailable; failing the capture open (idle-off unenforceable)"
            );
            source.stop();
            return Err(crate::DaemonError::Capture(e));
        }
        Err(EmitterOpenError::Activation(e)) => {
            tracing::warn!(error = %e, dev = %dev.display(), "emitter activation failed");
            EmitterGuard::failed(emitter_cfg.cloned())
        }
    };
    tracing::info!(protection = ?emitter.protection_level(), "emitter ready");

    if let Err(e) = source.stream_on() {
        // Dark first, while the camera is still this opener's. Should the
        // write fail, the guard's drop tries once more on the way out.
        emitter.disarm();
        source.stop();
        return Err(capture_err(e));
    }
    Ok(EmitterSource::new(source, emitter))
}

/// Owns the IR emitter for one open capture: on while a measurement reads
/// frames, dark otherwise (spec §4.10.2, issues #30 and #46).
///
/// A frame request keeps the emitter on, for as long as the requests keep
/// coming — there is no cap on the length of a measurement. What is bounded
/// is on-time with nobody reading: once nothing has asked for a frame for
/// `idle_off_ms` (default 2000, from quirks) the emitter is forced off, and
/// it comes back, after a cooldown of [`DEFAULT_COOLDOWN_MS`], with the next
/// request. Two paths share one serialized state ([`Shared`]):
///
/// - **Frame demand** (`frame_requested` before every pull, `rearm` on
///   start, `ensure_on` on verify entry) records the request and is the only
///   path that ever turns the emitter on — the background never re-arms.
/// - **The off-only watchdog thread** ends an on-window nobody is reading
///   from: the 30 s warm window after an authentication, an indefinitely
///   blocked `next_frame`, a consumer that stalled. It can only ever darken;
///   it exits and is joined on drop. Deadlines are exact; a
///   [`WATCHDOG_POLL`] wait bounds how far a wake can overshoot (plus normal
///   scheduler/ioctl latency) — no unbounded idle on-state, no hard-realtime
///   promise.
///
/// Failure semantics:
///
/// - A force-off write that fails leaves the phase `On`, so the watchdog
///   keeps retrying at poll granularity for as long as nothing asks for a
///   frame, and `Drop` is the final backstop.
/// - A turn-on write that fails fails closed: the emitter stays dark and
///   retries are paced by the cooldown (re-anchored on each failure), so
///   verification sees dark frames rather than mislabelled ones.
/// - Transition waits (`ensure_on`/`rearm`) wait out the *full* cooldown,
///   bounded by [`TRANSITION_WAIT_CAP`]; on a misbehaving clock the emitter
///   stays dark rather than skipping the cooldown.
/// - A watchdog thread spawn that fails fails the guard (and the capture
///   open, via [`activate_emitter`]'s caller): the emitter is darkened
///   first, never left lit by an open that silently degraded.
/// - A watchdog thread that has ended ends the capture: the frame-demand
///   path sees it, forces the emitter off, never lights it again and fails
///   every request from then on (`fail_closed_if_unguarded`). It only ever
///   keeps a window open, so without the watchdog nothing would close one.
///
/// One writer (issue #59). The control belongs to the device, not to a
/// guard, and one daemon can hold several guards for one camera: an
/// enrollment that sits stopped on its review page, an authentication that
/// measures meanwhile. What keeps them from switching each other's light off
/// is that only the capture that holds the camera writes the control. A
/// capture takes the camera's buffers before it writes, when it is opened
/// ([`open_capture`]) and when it is resumed; a camera gives its buffers to
/// one holder at a time; a stop darkens before it gives them back; and a
/// guard that is dark by its own last write writes nothing more, not even
/// when it is dropped. The one writer left without the camera is the
/// watchdog finishing a stop whose force-off failed: an emitter that may be
/// lit and unseen outweighs a measurement that may be running.
///
/// The guard does not read the control back, per frame or now and then. It
/// was weighed and left out:
///
/// - With one writer at a time the guard's own record is the control's
///   value. The case that showed otherwise, an open that armed and was then
///   refused the camera, no longer writes.
/// - Only one of the two mismatches could be acted on. "Recorded on, reads
///   off" could be lit again. "Recorded dark, reads on" must be left alone:
///   it is another capture measuring, and a guard enforcing its own record
///   there would be #59 again.
/// - The one that is left fails safe unaided. An emitter something else
///   switched off gives dark frames, which match nobody and enrol nothing,
///   and the next stop and start writes the control afresh.
/// - A read is a control transfer on a streaming camera, about once a second
///   for every scan and authentication on every device in the quirk table,
///   and a firmware need not echo the payload byte for byte. Lighting the
///   emitter again on a mismatch that is only an echo would bring back the
///   off/on cycle #46 removed. None of it has been measured on a device.
///
/// Should a writer outside the daemon turn up in practice, the place for a
/// check is `frame_requested`, rate-limited on the guard's own clock.
///
/// Serialization and timing (accepted limitation, review N3): both paths run
/// their XU control transfers while holding the shared mutex, so a slow or
/// hung ioctl in one path stalls the other, the 50 ms poll promise degrades
/// to the ioctl duration, and `Drop`'s join waits out an in-flight ioctl.
/// Kernel USB control-transfer timeouts bound the stall. Enforcement is
/// never lost — whichever thread is inside the ioctl is the one enforcing or
/// darkening — but this is scheduler/ioctl-latency bounded, **no hard
/// realtime guarantee**.
struct EmitterGuard<T: XuTransport + Send + 'static> {
    shared: SharedLock<T>,
    watchdog: Option<JoinHandle<()>>,
}

/// Watchdog poll granularity. The idle deadline itself is exact; this
/// bounds only how long a wake can overshoot it (plus normal scheduler and
/// ioctl latency). Not a hard-realtime promise.
const WATCHDOG_POLL: Duration = Duration::from_millis(50);

/// Hard cap on the bounded cooldown wait in the verify/start transition
/// paths. The cooldown is 300 ms by default; the cap trips only if the clock
/// misbehaves (e.g. a mock clock nobody advances), in which case the emitter
/// stays dark — fail closed, never skip the cooldown.
const TRANSITION_WAIT_CAP: Duration = Duration::from_secs(1);

/// MMAP ring depth used by `IrUvc::start` (4 buffers). After a control
/// transition every queued buffer may hold a frame captured before the write
/// landed.
const RING_DEPTH: usize = 4;
/// Frames discarded after each emitter control transition on a stream that
/// is running (an idle force-off, the re-arm that follows it on frame
/// demand or on verify entry): **all** `RING_DEPTH` buffers may hold frames
/// captured before the write landed (the consumer can stall between pulls),
/// so the drain must empty the whole ring — `RING_DEPTH - 1` would let the
/// last pre-write frame through. An open and a resume write the control
/// before the stream starts and have nothing to discard.
const TRANSITION_DISCARD_FRAMES: usize = RING_DEPTH;

type SharedLock<T> = std::sync::Arc<(std::sync::Mutex<Shared<T>>, std::sync::Condvar)>;

/// The serialized emitter control state, shared between the frame-demand
/// path (which owns `&mut` via the source) and the watchdog thread.
struct Shared<T: XuTransport> {
    xu: Option<Box<SafeXu<T>>>,
    cfg: Option<EmitterCfg>,
    outcome: ApplyOutcome,
    cycle: EmitterCycle,
    /// Flood control for repeated failed control writes: warn on the first
    /// failure of an episode, debug afterwards; reset on any success.
    write_failure_warned: bool,
    /// A turn-on write that reported failure may nonetheless have lit the
    /// device (a control transfer can fail after the value landed). When the
    /// follow-up force-off also fails, the device state is unknown-but-
    /// possibly-lit; the watchdog then enforces it like an on-window until a
    /// force-off succeeds. The frame-demand path never re-arms out of it
    /// without going through a turn-on (whose `apply_on_gated` force-offs
    /// first), so no window is ever opened on a state nobody knows.
    unknown_lit: bool,
    /// Monotonic count of successful control transitions (turn-on or
    /// force-off, from any path). Frame consumers diff it to flush the
    /// buffered frames that predate each write.
    transitions: u64,
    /// A frame pull has begun and not returned. Only tells the two reasons
    /// for an idle expiry apart in the log: a pull that hangs is a camera
    /// that stopped delivering, not a capture nobody reads.
    pull_in_flight: bool,
    /// The watchdog thread has ended without having been told to. Nothing
    /// would darken an unread emitter any more, so this guard never lights
    /// it again (see [`EmitterGuard::fail_closed_if_unguarded`]).
    unguarded: bool,
    clock: Box<dyn Clock + Send + Sync>,
    poll: Duration,
    shutdown: bool,
}

/// Locks the shared state. A poisoned mutex means a panic happened mid-write;
/// the state may be stale, but continuing is the fail-safe choice: the
/// watchdog keeps enforcing the idle limit and `Drop` still darkens.
fn lock_shared<T: XuTransport>(shared: &SharedLock<T>) -> std::sync::MutexGuard<'_, Shared<T>> {
    shared
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<T: XuTransport> Shared<T> {
    fn now(&self) -> Instant {
        self.clock.now()
    }

    fn activatable(&self) -> bool {
        self.outcome == ApplyOutcome::Activated
            && self.xu.is_some()
            && self.cfg.is_some()
            && !self.unguarded
    }

    /// Log a failed control write: warn on the first failure of an episode,
    /// debug afterwards (a retry loop must not flood the journal).
    fn log_write_failure(&mut self, msg: &str, e: String) {
        if self.write_failure_warned {
            tracing::debug!(error = %e, "{msg}");
        } else {
            tracing::warn!(error = %e, "{msg}");
            self.write_failure_warned = true;
        }
    }

    /// Attempt to turn the emitter on. On success, records the fresh
    /// on-window and a transition. Returns whether the device is now driven on.
    fn turn_on(&mut self) -> bool {
        if !self.activatable() {
            return false;
        }
        let outcome = {
            let (Some(xu), Some(cfg)) = (self.xu.as_mut(), self.cfg.as_ref()) else {
                return false;
            };
            let mut ctrl = EmitterController::new(xu.as_mut(), cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    Ok(ApplyOutcome::Activated)
                }
                other => other,
            }
        };
        match outcome {
            Ok(ApplyOutcome::Activated) => {
                self.cycle.activate(self.now());
                self.transitions += 1;
                self.write_failure_warned = false;
                self.unknown_lit = false;
                true
            }
            Ok(_) => false,
            Err(e) => {
                self.log_write_failure(
                    "emitter turn-on write failed; staying dark (fail closed)",
                    e.to_string(),
                );
                // The failed write may nonetheless have lit the device (a
                // control transfer can fail after the value landed): darken
                // immediately so the state is known again.
                if !self.darken() {
                    self.unknown_lit = true;
                }
                false
            }
        }
    }

    /// Attempt to force the emitter off. On success, records the cooldown and
    /// a transition. Returns whether the force-off write succeeded.
    fn darken(&mut self) -> bool {
        let (Some(xu), Some(cfg)) = (self.xu.as_mut(), self.cfg.as_ref()) else {
            // Unreachable while cycling (phase `On` requires `Activated`,
            // which requires both fields); report success because there is
            // nothing this guard could darken.
            return true;
        };
        match force_off_lib(xu.as_mut(), cfg) {
            Ok(()) => {
                self.cycle.force_off(self.now());
                self.transitions += 1;
                self.write_failure_warned = false;
                self.unknown_lit = false;
                true
            }
            Err(e) => {
                self.log_write_failure(
                    "emitter force-off write failed; the emitter may still be lit and the \
                     watchdog keeps retrying",
                    e,
                );
                false
            }
        }
    }

    /// Idle expiry (watchdog): force off, log how long nothing asked for a
    /// frame and how long the window was open.
    ///
    /// Two events end here and they are not alike. Nobody reading is how the
    /// window of every authentication ends once its capture is left open: a
    /// line at info. A pull that began and has not returned is a camera that
    /// stopped delivering under a measurement, and is said so, as a warning.
    fn expire_and_log(&mut self) {
        let now = self.now();
        let millis = |d: Option<Duration>| d.map(|d| d.as_millis() as u64).unwrap_or(0);
        let idle_ms = millis(self.cycle.idle_elapsed(now));
        let on_ms = millis(self.cycle.on_elapsed(now));
        let idle_off_ms = self.cycle.idle_off_ms();
        if !self.darken() {
            return;
        }
        if self.pull_in_flight {
            tracing::warn!(
                waiting_ms = idle_ms,
                on_ms = on_ms,
                idle_off_ms = idle_off_ms,
                "emitter forced off: a frame pull has not returned; the camera \
                 has stopped delivering frames (spec §4.10.2)"
            );
        } else {
            tracing::info!(
                idle_ms = idle_ms,
                on_ms = on_ms,
                idle_off_ms = idle_off_ms,
                "emitter forced off: no frame requested (spec §4.10.2)"
            );
        }
    }

    /// The watchdog thread is gone: darken, and never light again. Returns
    /// the error every request for light or for a frame is answered with
    /// from here on.
    ///
    /// A force-off that fails is tried again by the next request, there
    /// being no watchdog left to retry it; `Drop` is the backstop as ever.
    fn fail_closed_unguarded(&mut self) -> CaptureError {
        if !self.unguarded {
            self.unguarded = true;
            tracing::error!(
                "emitter watchdog thread has ended: nothing would darken an unread \
                 emitter, so it is forced off and this capture fails"
            );
        }
        if self.cycle.phase() == CyclePhase::On || self.unknown_lit {
            let was_on = self.cycle.phase() == CyclePhase::On;
            if self.darken() && was_on {
                let now = self.now();
                self.cycle.deactivate(now);
            }
        }
        CaptureError::Device(
            "the emitter watchdog is not running; the emitter is kept off and the capture \
             cannot go on"
                .into(),
        )
    }

    /// Cooldown re-arm (frame path only): turn on, log the transition.
    /// Returns whether the device is now on.
    fn rearm_after_cooldown(&mut self) -> bool {
        if self.turn_on() {
            tracing::info!(
                cooldown_ms = self.cycle.cooldown_ms(),
                "emitter re-armed on frame demand"
            );
            true
        } else {
            false
        }
    }

    /// What the watchdog does each time it wakes: darken an on-window that
    /// nothing has read from for longer than the idle limit, and say how
    /// long there is nothing to do.
    fn watchdog_step(&mut self) -> WatchdogStep {
        match self.cycle.phase() {
            CyclePhase::On => {
                let now = self.now();
                if self.cycle.tick(now) == CycleAction::Expire {
                    self.expire_and_log();
                    if self.cycle.phase() == CyclePhase::On {
                        // The force-off write failed: pace the retry
                        // instead of hammering the device.
                        WatchdogStep::Sleep(self.poll)
                    } else {
                        WatchdogStep::Darkened
                    }
                } else {
                    let left = self.cycle.idle_left(now).unwrap_or(self.poll);
                    WatchdogStep::Sleep(left.min(self.poll))
                }
            }
            // Cooldown/Off: nothing to enforce — re-arm is never ours.
            // Exception: an unknown-but-possibly-lit state left by a
            // partially-applied failed turn-on whose follow-up force-off
            // also failed. Enforce it like an on-window until a force-off
            // succeeds.
            _ if self.unknown_lit => {
                if self.darken() {
                    WatchdogStep::Darkened
                } else {
                    WatchdogStep::Sleep(self.poll)
                }
            }
            _ => WatchdogStep::Sleep(self.poll),
        }
    }
}

/// Outcome of one [`Shared::watchdog_step`].
enum WatchdogStep {
    /// The emitter was just forced off. Waiters are told, and the state is
    /// looked at again straight away.
    Darkened,
    /// Nothing to do for this long, unless woken earlier.
    Sleep(Duration),
}

impl<T: XuTransport + Send + 'static> EmitterGuard<T> {
    /// A guard for a device that could not be activated. Never cycles and
    /// needs no watchdog: the emitter was never ours to control.
    fn failed(cfg: Option<EmitterCfg>) -> Self {
        Self {
            shared: std::sync::Arc::new((
                std::sync::Mutex::new(Shared {
                    xu: None,
                    cfg,
                    outcome: ApplyOutcome::SkippedAlwaysOn,
                    cycle: EmitterCycle::new(DEFAULT_IDLE_OFF_MS, DEFAULT_COOLDOWN_MS),
                    write_failure_warned: false,
                    unknown_lit: false,
                    transitions: 0,
                    pull_in_flight: false,
                    unguarded: false,
                    clock: Box::new(SystemClock),
                    poll: WATCHDOG_POLL,
                    shutdown: false,
                }),
                std::sync::Condvar::new(),
            )),
            watchdog: None,
        }
    }

    /// A guard for a device whose initial gated activation has already run
    /// (`outcome`). When activated, the first on-window starts now and the
    /// off-only watchdog thread is spawned.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the activated guard's watchdog thread cannot be
    /// spawned: nothing would then end an on-window that nobody reads from —
    /// exactly the warm-window gap the watchdog exists to close. The emitter
    /// is darkened before failing (fail closed), and the caller must fail
    /// the capture open.
    fn new(
        xu: Box<SafeXu<T>>,
        cfg: Option<EmitterCfg>,
        outcome: ApplyOutcome,
        idle_off_ms: u32,
        cooldown_ms: u32,
        clock: Box<dyn Clock + Send + Sync>,
        poll: Duration,
    ) -> Result<Self, String> {
        Self::new_with_spawner(
            xu,
            cfg,
            outcome,
            idle_off_ms,
            cooldown_ms,
            clock,
            poll,
            spawn_watchdog_thread,
        )
    }

    /// [`Self::new`] with an injectable watchdog spawn — the seam for the
    /// spawn-failure regression.
    // The argument list mirrors `new` plus the spawn seam; a params struct
    // would obscure the one-to-one correspondence at every call site.
    #[allow(clippy::too_many_arguments)]
    fn new_with_spawner(
        xu: Box<SafeXu<T>>,
        cfg: Option<EmitterCfg>,
        outcome: ApplyOutcome,
        idle_off_ms: u32,
        cooldown_ms: u32,
        clock: Box<dyn Clock + Send + Sync>,
        poll: Duration,
        spawner: impl FnOnce(SharedLock<T>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> Result<Self, String> {
        let mut state = Shared {
            xu: Some(xu),
            cfg,
            outcome,
            cycle: EmitterCycle::new(idle_off_ms, cooldown_ms),
            write_failure_warned: false,
            unknown_lit: false,
            transitions: 0,
            pull_in_flight: false,
            unguarded: false,
            clock,
            poll,
            shutdown: false,
        };
        if outcome == ApplyOutcome::Activated {
            state.cycle.activate(state.now());
        }
        let shared: SharedLock<T> =
            std::sync::Arc::new((std::sync::Mutex::new(state), std::sync::Condvar::new()));
        let watchdog = if outcome == ApplyOutcome::Activated {
            match spawner(shared.clone()) {
                Ok(handle) => Some(handle),
                Err(e) => {
                    // Fail closed (N2): without the watchdog nothing ends an
                    // on-window once frame demand stops, as it silently does
                    // during the warm window. Darken before refusing, so a
                    // capture open that fails here never leaves the emitter
                    // lit.
                    let mut s = lock_shared(&shared);
                    if let (Some(mut xu), Some(cfg)) = (s.xu.take(), s.cfg.as_ref()) {
                        if let Err(fe) = force_off_lib(xu.as_mut(), cfg) {
                            tracing::error!(
                                error = %fe,
                                "could not darken the emitter after the watchdog spawn failure; \
                                 the ExecStopPost backstop remains"
                            );
                        }
                    }
                    drop(s);
                    tracing::error!(
                        error = %e,
                        "emitter watchdog thread could not be spawned; failing the capture open"
                    );
                    return Err(format!("spawn the emitter watchdog thread: {e}"));
                }
            }
        } else {
            None
        };
        Ok(Self { shared, watchdog })
    }

    fn protection_level(&self) -> ProtectionLevel {
        match self.lock().outcome {
            ApplyOutcome::Activated => ProtectionLevel::Full,
            ApplyOutcome::SkippedVendorXuNoConsent | ApplyOutcome::SkippedAlwaysOn => {
                ProtectionLevel::Reduced
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared<T>> {
        lock_shared(&self.shared)
    }

    /// Frame path, before every pull: the request is what keeps the emitter
    /// on, and what turns it back on after the watchdog darkened it. The
    /// pull lasts for as long as the returned [`PullInFlight`] is held; it
    /// carries the transitions counter for the caller's buffered-frame
    /// flush.
    fn frame_requested(&self) -> Result<PullInFlight<'_, T>, CaptureError> {
        self.fail_closed_if_unguarded()?;
        let cvar = &self.shared.1;
        let mut s = lock_shared(&self.shared);
        let now = s.now();
        s.cycle.note_demand(now);
        s.pull_in_flight = true;
        // With the request noted an on-window cannot be idle, so the one
        // action left for this path is the re-arm. Ending an idle window is
        // the watchdog's: a pull that comes late finds the emitter either
        // darkened already, or lit and wanted again.
        if s.cycle.tick(now) == CycleAction::Rearm {
            // L1: a failed turn-on re-anchors the cooldown so the next
            // retry is paced by the cooldown, not the frame rate.
            if !s.rearm_after_cooldown() {
                let now = s.now();
                s.cycle.enter_cooldown(now);
            }
            cvar.notify_all();
        }
        Ok(PullInFlight {
            guard: self,
            transitions: s.transitions,
        })
    }

    /// Whether the watchdog thread has ended although nobody shut it down.
    /// It leaves its loop on `shutdown` alone, which only `Drop` sets, so a
    /// thread that is finished while the guard lives died: a panic in a
    /// build that unwinds, or a defect in the loop.
    fn watchdog_has_ended(&self) -> bool {
        self.watchdog
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
    }

    /// The check every request for light or for a frame begins with (issue
    /// #59). Since #46 the frame path only ever keeps an on-window open;
    /// ending one is the watchdog's alone. With the watchdog gone a capture
    /// would light the emitter and leave it lit when the reading stops,
    /// unseen. So the capture ends instead: the emitter is forced off, is
    /// not lit again, and the request fails. Looking costs one atomic read.
    fn fail_closed_if_unguarded(&self) -> Result<(), CaptureError> {
        if !self.watchdog_has_ended() {
            return Ok(());
        }
        Err(self.lock().fail_closed_unguarded())
    }

    /// Start path (resume after stop): wait out any remaining cooldown
    /// (bounded), then re-arm with a fresh window. While already on (the
    /// first start, or a stop whose force-off failed) there is nothing to
    /// write: frames are about to be read, which is demand.
    fn rearm(&self) -> Result<u64, CaptureError> {
        self.fail_closed_if_unguarded()?;
        let cvar = &self.shared.1;
        if !self.wait_for_rearm_allowed(cvar) {
            return Ok(self.lock().transitions);
        }
        let mut s = lock_shared(&self.shared);
        if s.cycle.phase() == CyclePhase::On {
            let now = s.now();
            s.cycle.note_demand(now);
            return Ok(s.transitions);
        }
        if s.outcome != ApplyOutcome::Activated {
            return Ok(s.transitions);
        }
        if !s.rearm_after_cooldown() {
            let now = s.now();
            s.cycle.enter_cooldown(now);
        }
        cvar.notify_all();
        Ok(s.transitions)
    }

    /// Verify path: wait out any remaining cooldown (bounded), then turn on
    /// with a fresh window. While already on the control is not rewritten;
    /// the verification that is about to read frames is demand, so it does
    /// not start in a window the watchdog is a moment away from ending.
    fn ensure_on(&self) -> Result<u64, CaptureError> {
        self.fail_closed_if_unguarded()?;
        let cvar = &self.shared.1;
        if !self.wait_for_rearm_allowed(cvar) {
            return Ok(self.lock().transitions);
        }
        let mut s = lock_shared(&self.shared);
        if s.cycle.phase() == CyclePhase::On {
            let now = s.now();
            s.cycle.note_demand(now);
            return Ok(s.transitions);
        }
        if !s.rearm_after_cooldown() {
            let now = s.now();
            s.cycle.enter_cooldown(now);
        }
        cvar.notify_all();
        Ok(s.transitions)
    }

    /// Bounded wait until a turn-on is allowed (full cooldown honoured,
    /// including dark time already spent in `Off`). Returns `false` if the
    /// wait hit [`TRANSITION_WAIT_CAP`] — the caller then stays dark rather
    /// than skipping the cooldown.
    fn wait_for_rearm_allowed(&self, cvar: &std::sync::Condvar) -> bool {
        let started = Instant::now();
        loop {
            let wait = {
                let s = self.lock();
                if s.cycle.phase() == CyclePhase::On {
                    return true;
                }
                s.cycle.rearm_allowed_in(s.now())
            };
            if wait.is_zero() {
                return true;
            }
            if started.elapsed() + wait > TRANSITION_WAIT_CAP {
                tracing::warn!(
                    waited_ms = started.elapsed().as_millis() as u64,
                    "emitter transition wait exceeded its cap; staying dark (fail closed)"
                );
                return false;
            }
            let s = self.lock();
            // Wake early on a transition (e.g. the watchdog forcing off
            // changes nothing here, but a concurrent turn-on does) and
            // otherwise re-check at poll granularity.
            let (guard, _) = cvar
                .wait_timeout(s, wait.min(WATCHDOG_POLL))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(guard);
        }
    }

    /// Stop path: darken and fully deactivate. On a failed write the phase
    /// stays `On` — the stream is stopped, so no frame is requested any
    /// more, and the watchdog forces off once the idle limit has passed and
    /// keeps retrying until the write succeeds. A `start` that comes first
    /// finds the phase `On`, does not double-arm, and carries on with the
    /// emitter lit. `Drop` is the final backstop.
    fn disarm(&self) {
        let cvar = &self.shared.1;
        let mut s = lock_shared(&self.shared);
        if s.cycle.phase() == CyclePhase::Off {
            return;
        }
        if s.darken() {
            let now = s.now();
            s.cycle.deactivate(now);
            cvar.notify_all();
        }
    }
}

/// A frame pull that has begun and not yet returned. Dropping it is the
/// pull returning, whichever way it ended.
struct PullInFlight<'a, T: XuTransport + Send + 'static> {
    guard: &'a EmitterGuard<T>,
    /// [`Shared::transitions`] as the pull began.
    transitions: u64,
}

impl<T: XuTransport + Send + 'static> Drop for PullInFlight<'_, T> {
    fn drop(&mut self) {
        self.guard.lock().pull_in_flight = false;
    }
}

/// Spawns the off-only watchdog thread for `shared`. The indirection is the
/// injection seam for the spawn-failure regression (`new_with_spawner`).
fn spawn_watchdog_thread<T: XuTransport + Send + 'static>(
    shared: SharedLock<T>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("emitter-watchdog".into())
        .spawn(move || watchdog_loop(shared))
}

/// The off-only watchdog: ends an on-window that nothing has read from for
/// longer than the idle limit, without any frame being asked for. It can
/// only darken; re-arm belongs exclusively to the frame-demand path. Exits
/// when `shutdown` is set (drop joins it).
fn watchdog_loop<T: XuTransport + Send + 'static>(shared: SharedLock<T>) {
    let cvar = &shared.1;
    // One guard for the whole loop, given up only inside the wait: a wake-up
    // sent between a decision and the wait that follows it cannot be missed.
    let mut s = lock_shared(&shared);
    loop {
        if s.shutdown {
            return;
        }
        match s.watchdog_step() {
            WatchdogStep::Darkened => cvar.notify_all(),
            WatchdogStep::Sleep(d) => {
                s = cvar
                    .wait_timeout(s, d)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        }
    }
}

impl<T: XuTransport + Send + 'static> Drop for EmitterGuard<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.watchdog.take() {
            {
                let mut s = self.lock();
                s.shutdown = true;
            }
            self.shared.1.notify_all();
            if let Err(e) = handle.join() {
                if e.downcast_ref::<&'static str>().is_some()
                    || e.downcast_ref::<String>().is_some()
                {
                    // The frame path fails the capture once it sees the
                    // thread gone; what is left to do here is the force-off
                    // below, if the emitter may still be lit.
                    tracing::warn!(
                        "emitter watchdog thread had panicked; darkening whatever this \
                         capture may have left lit"
                    );
                }
            }
        }
        let mut s = self.lock();
        // Darken what this guard may have left lit, and nothing else: the
        // control is the device's, and a guard that is dark by its own last
        // write may be ending next to another capture that is measuring
        // (see "One writer" on [`EmitterGuard`]).
        let may_be_lit = s.cycle.phase() == CyclePhase::On || s.unknown_lit;
        if let (Some(mut xu), Some(cfg)) = (s.xu.take(), s.cfg.as_ref()) {
            if may_be_lit {
                let _ = force_off_lib(xu.as_mut(), cfg);
            }
        }
    }
}

/// Write the `namtor emitter-off` record for `dev`.
///
/// The device's USB identity is recovered by walking sysfs for the USB device
/// that owns this node, so the backstop can re-resolve the node after a
/// renumber instead of trusting a `/dev/videoN` path that the kernel is free
/// to reassign on the next boot.
fn record_emitter_state(dev: &Path, cfg: &EmitterCfg, state_path: &Path) -> Result<(), String> {
    let unit = cfg.unit.ok_or("emitter config has no unit")?;
    let selector = cfg.selector.ok_or("emitter config has no selector")?;
    if cfg.payload_off.is_empty() {
        return Err("emitter config has an empty payload_off".into());
    }

    let sysfs_root = std::env::var("NAMTOR_SYSFS_ROOT").unwrap_or_else(|_| "/sys".to_string());
    let (vid, pid, interface) = usb_identity_of(Path::new(&sysfs_root), dev)
        .ok_or_else(|| format!("no USB device in sysfs owns {}", dev.display()))?;

    let state = EmitterState {
        vid,
        pid,
        interface,
        device: dev.to_path_buf(),
        unit,
        selector,
        payload_off: cfg.payload_off.clone(),
    };
    state.write(state_path)
}

/// Find the USB vendor/product and UVC interface number that own `node`.
fn usb_identity_of(sysfs_root: &Path, node: &Path) -> Option<(u16, u16, u8)> {
    let devices = namtor_hwdb::sysfs::enumerate_usb(sysfs_root).ok()?;
    for usb in &devices {
        let Ok(nodes) = namtor_hwdb::nodes::correlate_nodes(usb) else {
            continue;
        };
        if let Some(n) = nodes.iter().find(|n| n.dev_path == node) {
            return Some((usb.vid, usb.pid, n.interface));
        }
    }
    None
}

/// Why opening a camera's emitter failed. The two classes must not be
/// conflated: an activation failure degrades to a non-activatable guard
/// (existing skipped semantics), while a watchdog spawn failure means
/// nothing would darken the emitter once frame demand stops — the capture
/// open must fail.
enum EmitterOpenError {
    /// Activation itself failed (no emitter config, device open error, gated
    /// apply error). The emitter was never lit by us; the caller degrades to
    /// [`EmitterGuard::failed`].
    Activation(String),
    /// The mandatory off-only watchdog could not be spawned. Fail the
    /// capture open (N2): falling back would silently drop the autonomous
    /// idle-off.
    Watchdog(String),
}

fn activate_emitter(
    dev: &Path,
    emitter_cfg: Option<&EmitterCfg>,
    state_path: &Path,
) -> Result<EmitterGuard<namtor_uvc::device::V4l2Device>, EmitterOpenError> {
    use namtor_uvc::device::V4l2Device;

    let cfg = emitter_cfg.ok_or_else(|| {
        EmitterOpenError::Activation("no emitter config for selected device".to_string())
    })?;

    // Record how to darken this emitter BEFORE turning it on, so the record
    // exists even if we die between here and the first frame. `ExecStopPost`
    // reads it after SIGKILL, when nothing can be asked of this process. A
    // failure to write is logged, not fatal: refusing to authenticate because
    // a backstop file could not be written would be the worse trade.
    if let Err(e) = record_emitter_state(dev, cfg, state_path) {
        tracing::warn!(
            error = %e,
            "could not record emitter state; the ExecStopPost backstop will have nothing to read"
        );
    }

    let v4l2_dev = V4l2Device::open(dev)
        .map_err(|e| EmitterOpenError::Activation(format!("open {}: {e}", dev.display())))?;
    arm_emitter(
        Box::new(SafeXu::new(v4l2_dev)),
        cfg,
        Box::new(SystemClock),
        WATCHDOG_POLL,
    )
}

/// The idle limit the watchdog runs with for this device: the quirk's
/// `[emitter.lifecycle] idle_off_ms`, kept within the range a watchdog can
/// do its work in (see [`LifecycleCfg::IDLE_OFF_MS_MIN`] and
/// [`LifecycleCfg::IDLE_OFF_MS_MAX`]), or the default without one. A quirk
/// that asked for something else is told, once per open: taken as written, 0
/// made the emitter go off and on and a huge value switched the watchdog off
/// (issue #58).
fn idle_off_ms_of(cfg: &EmitterCfg) -> u32 {
    let Some(lifecycle) = cfg.lifecycle.as_ref() else {
        return DEFAULT_IDLE_OFF_MS;
    };
    let used = lifecycle.idle_off_ms_in_range();
    if used != lifecycle.idle_off_ms {
        tracing::warn!(
            written = lifecycle.idle_off_ms,
            used = used,
            min = LifecycleCfg::IDLE_OFF_MS_MIN,
            max = LifecycleCfg::IDLE_OFF_MS_MAX,
            "quirk [emitter.lifecycle] idle_off_ms is outside the supported range; \
             using the nearest limit"
        );
    }
    used
}

/// Lights the emitter through `xu` and hands it to a guard: the part of
/// [`activate_emitter`] that does not need the device to be a real one.
fn arm_emitter<T: XuTransport + Send + 'static>(
    mut xu: Box<SafeXu<T>>,
    cfg: &EmitterCfg,
    clock: Box<dyn Clock + Send + Sync>,
    poll: Duration,
) -> Result<EmitterGuard<T>, EmitterOpenError> {
    let idle_off_ms = idle_off_ms_of(cfg);

    let outcome = {
        let mut ctrl = EmitterController::new(&mut xu, cfg);
        let r = ctrl.apply_on_gated(&EnvConsent);
        match r {
            Ok(o) => {
                if o == ApplyOutcome::Activated {
                    ctrl.release_to_guard();
                }
                o
            }
            Err(e) => {
                return Err(EmitterOpenError::Activation(format!(
                    "emitter gated apply failed: {e}"
                )))
            }
        }
    };

    EmitterGuard::new(
        xu,
        Some(cfg.clone()),
        outcome,
        idle_off_ms,
        DEFAULT_COOLDOWN_MS,
        clock,
        poll,
    )
    .map_err(EmitterOpenError::Watchdog)
}

struct EmitterSource<
    S: namtor_capture::ir_uvc::Streamer,
    P: namtor_capture::ir_uvc::EmitterPolicy,
    T: XuTransport + Send + 'static,
> {
    // Declared, and so dropped, before the stream: the emitter is darkened
    // while the camera is still this capture's.
    emitter: EmitterGuard<T>,
    source: namtor_capture::ir_uvc::IrUvc<S, P>,
    flush: RingFlush,
}

/// Which buffered frames a source still has to discard.
#[derive(Debug, Default)]
struct RingFlush {
    /// Last seen [`Shared::transitions`] value; each new transition (from any
    /// path, including the watchdog) schedules a ring flush.
    seen_transitions: u64,
    /// Buffered frames to discard before handing out the next real frame.
    pending: usize,
}

impl RingFlush {
    /// A stream has just been started, after the control was last written
    /// (`transitions` as of that write): its ring holds no frame from before
    /// any transition up to then, and whatever was still to be discarded
    /// went with the old stream's buffers.
    fn stream_started(&mut self, transitions: u64) {
        self.seen_transitions = transitions;
        self.pending = 0;
    }

    /// Schedule a full ring drain for every transition that happened since
    /// the last pull, whichever path made it.
    fn absorb(&mut self, transitions: u64) {
        let delta = transitions.saturating_sub(self.seen_transitions);
        self.seen_transitions = transitions;
        self.pending = self
            .pending
            .saturating_add(delta as usize * TRANSITION_DISCARD_FRAMES);
    }
}

impl<
        S: namtor_capture::ir_uvc::Streamer,
        P: namtor_capture::ir_uvc::EmitterPolicy,
        T: XuTransport + Send + 'static,
    > EmitterSource<S, P, T>
{
    fn new(source: IrUvc<S, P>, emitter: EmitterGuard<T>) -> Self {
        Self {
            source,
            emitter,
            flush: RingFlush::default(),
        }
    }
}

impl<
        S: namtor_capture::ir_uvc::Streamer,
        P: namtor_capture::ir_uvc::EmitterPolicy,
        T: XuTransport + Send + 'static,
    > CaptureSource for EmitterSource<S, P, T>
{
    fn caps(&self) -> namtor_capture::source::SourceCaps {
        self.source.caps()
    }

    fn start(&mut self) -> Result<(), namtor_capture::source::CaptureError> {
        // The three steps of [`open_capture`], for the same reasons: take
        // the camera, light the emitter, start the stream. A resume that
        // finds the camera with somebody else fails at the take, and has
        // written nothing.
        //
        // And before any of it: a capture whose watchdog is gone is not
        // started.
        self.emitter.fail_closed_if_unguarded()?;
        self.source.take()?;
        // Resume after a Stop: `stop` darkened the emitter, so light it again
        // now that frames are about to come. Nothing is written when it is
        // on already (a stop whose force-off failed); waits out any
        // remaining cooldown, bounded.
        let transitions = match self.emitter.rearm() {
            Ok(transitions) => transitions,
            Err(e) => {
                self.source.stop();
                return Err(e);
            }
        };
        if let Err(e) = self.source.stream_on() {
            // Lit, and no stream to read under it: dark again before the
            // failure is reported, then the camera is given back.
            self.emitter.disarm();
            self.source.stop();
            return Err(e);
        }
        // Counted from the re-arm, not from now: a transition since (the
        // watchdog, had the stream been that slow to start) is drained for
        // at the next pull like any other.
        self.flush.stream_started(transitions);
        Ok(())
    }

    fn next_frame(
        &mut self,
    ) -> Result<Option<namtor_capture::frame::Frame>, namtor_capture::source::CaptureError> {
        let pull = self.emitter.frame_requested()?;
        self.flush.absorb(pull.transitions);
        // A control write (idle force-off, cooldown re-arm, verify entry)
        // invalidates the frames queued in the V4L2 ring before it landed:
        // drain the ring before handing out a real frame. The transition may
        // have been made by the watchdog while no pull was running.
        while self.flush.pending > 0 {
            self.flush.pending -= 1;
            self.source.next_frame()?;
        }
        self.source.next_frame()
    }

    fn stop(&mut self) {
        // A stop must darken the emitter, not only halt the stream: the source
        // may be kept for a later Resume. See `EmitterGuard::disarm`. The
        // emitter first: stopping gives the camera up, and from then on the
        // control may be another capture's to write.
        self.emitter.disarm();
        self.source.stop();
    }

    fn ensure_illuminated(&mut self) {
        // An unguarded capture stays dark, and says why at the next pull.
        if let Ok(transitions) = self.emitter.ensure_on() {
            self.flush.absorb(transitions);
        }
    }
}

/// Opens a discovered camera into a capture source. Production uses
/// [`open_selected_camera`]; tests inject a stub.
type OpenFn = Box<dyn FnMut(&DiscoveredCamera) -> Result<Box<dyn CaptureSource>, String> + Send>;

/// Wires hotplug + suspend/resume reconciliation into the capture lifecycle.
///
/// On device removal of the selected node, or on suspend, the open capture is
/// closed (which forces the emitter off via [`EmitterGuard`]'s `Drop`). On
/// resume or re-add, the inventory is re-enumerated; if the camera renumbered
/// the stale path is invalidated and the new path is selected. A bounded
/// pending-request queue (via [`Reconciler`]) holds auth requests during
/// reconciliation and drops them if the queue overflows.
//
// allow(dead_code): NOT wired into the daemon, and not going to be as-is.
//
// This comment used to call wiring "a separate integration step", which read
// as though suspend and hotplug were handled and merely pending. They were
// not handled at all. The daemon now covers them with less machinery:
//
// - Hotplug and renumbering: both capture factories (`factory_with_*`)
//   re-enumerate sysfs on every open, and the auth capture is opened per PAM
//   request, so the next auth after a replug or a resume finds the camera
//   fresh without a long-lived reconciler.
// - Suspend: `app.rs` subscribes to logind's `PrepareForSleep` under a delay
//   inhibitor and calls `DaemonDispatcher::release_for_suspend` and
//   `Manager3Service::cancel_all_sessions`, which close every capture so the
//   IR emitter is dark before sleep.
//
// What this guard adds beyond that is draining auth requests queued across a
// resume, which the per-request model does not need because PAM clients do not
// queue. It is kept, with its tests, as the design reference for that
// behaviour; if a long-lived capture is ever introduced, this is where to
// start.
#[allow(dead_code)]
pub struct ReconcileGuard {
    hotplug: HotplugState,
    reconciler: Reconciler<fn()>,
    inventory: Box<dyn CameraInventory + Send>,
    configured: Option<String>,
    enrolled: Option<String>,
    open_fn: OpenFn,
    capture: Option<Box<dyn CaptureSource>>,
}

#[allow(dead_code)]
impl ReconcileGuard {
    pub fn new(
        inventory: Box<dyn CameraInventory + Send>,
        configured: Option<String>,
        enrolled: Option<String>,
        open_fn: OpenFn,
    ) -> Self {
        Self {
            hotplug: HotplugState::new(),
            reconciler: Reconciler::new(noop),
            inventory,
            configured,
            enrolled,
            open_fn,
            capture: None,
        }
    }

    pub fn capture_ready(&self) -> bool {
        self.hotplug.capture_ready() && self.capture.is_some()
    }

    pub fn last_outcome(&self) -> Option<&ReconcileOutcome> {
        self.reconciler.last_outcome()
    }

    #[allow(dead_code)]
    pub fn pending_count(&self) -> usize {
        self.reconciler.pending_count()
    }

    #[allow(dead_code)]
    pub fn capture_mut(&mut self) -> Option<&mut Box<dyn CaptureSource>> {
        self.capture.as_mut()
    }

    /// Closes the open capture (if any), which forces the emitter off via
    /// [`EmitterGuard`]'s `Drop`. Used on removal, suspend, and before a
    /// re-open on a renumbered path.
    pub fn close_capture(&mut self) {
        if let Some(mut src) = self.capture.take() {
            src.stop();
        }
    }

    /// Applies a hotplug device event. If the selected node was removed, the
    /// open capture is closed so the emitter is forced off.
    pub fn handle_device_event(&mut self, event: DeviceEvent) {
        let was_ready = self.hotplug.capture_ready();
        self.hotplug.apply(event);
        if was_ready && !self.hotplug.capture_ready() {
            self.close_capture();
        }
    }

    /// Applies a sleep event. On suspend the capture is closed (emitter off).
    /// On resume the inventory is re-enumerated, the camera re-selected
    /// (invalidating a stale path if renumbered), and — if found — re-opened;
    /// queued auth requests are drained for the caller to service. If no
    /// camera is found post-resume, `MissingCamera` is recorded and the
    /// caller must fall back to password.
    pub fn handle_sleep_event(&mut self, event: SleepEvent) {
        match event {
            SleepEvent::Suspend => {
                self.reconciler.handle(SleepEvent::Suspend);
                self.hotplug.handle_sleep(SleepEvent::Suspend);
                self.close_capture();
            }
            SleepEvent::Resume => {
                self.reconciler.handle(SleepEvent::Resume);
                self.hotplug.handle_sleep(SleepEvent::Resume);
                self.reopen_after_resume();
            }
        }
    }

    fn reopen_after_resume(&mut self) {
        let old_path = self.hotplug.selected_path().map(|p| p.to_path_buf());
        let discovered = self.rediscover();
        match discovered {
            Some((cam, path)) => {
                let outcome = match &old_path {
                    Some(old) if *old != path => ReconcileOutcome::StaleNode {
                        old: old.clone(),
                        new: path.clone(),
                    },
                    _ => ReconcileOutcome::Rediscovered { path: path.clone() },
                };
                self.reconciler.record_rediscovery(outcome);
                self.close_capture();
                match (self.open_fn)(&cam) {
                    Ok(src) => {
                        self.hotplug.apply(DeviceEvent::Add(cam.ir_node.clone()));
                        self.hotplug.set_selected(path);
                        self.hotplug.mark_reopened();
                        self.capture = Some(src);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "post-resume re-open failed");
                        self.reconciler
                            .record_rediscovery(ReconcileOutcome::MissingCamera);
                    }
                }
                let _ = self.reconciler.drain_ready();
            }
            None => {
                self.reconciler
                    .record_rediscovery(ReconcileOutcome::MissingCamera);
                let _ = self.reconciler.drain_ready();
            }
        }
    }

    fn rediscover(&self) -> Option<(DiscoveredCamera, PathBuf)> {
        let cameras = self.inventory.enumerate().ok()?;
        let sel = select_camera_from_inventory(
            &cameras,
            self.configured.as_deref(),
            self.enrolled.as_deref(),
        )?;
        Some((sel.camera.clone(), sel.camera.ir_node.dev_path.clone()))
    }

    /// Ensures a capture is open and ready. If the stream was invalidated
    /// (removal/suspend), re-discovers and re-opens. Returns an error if no
    /// camera can be found so the caller can fall back to password.
    pub fn prepare_capture(&mut self) -> Result<(), DaemonError> {
        if self.capture_ready() {
            return Ok(());
        }
        if self.capture.is_some() {
            self.close_capture();
        }
        let (cam, path) = self
            .rediscover()
            .ok_or_else(|| DaemonError::Capture("no IR camera found during reconcile".into()))?;
        let src = (self.open_fn)(&cam).map_err(DaemonError::Capture)?;
        self.hotplug.apply(DeviceEvent::Add(cam.ir_node.clone()));
        self.hotplug.set_selected(path);
        self.hotplug.mark_reopened();
        self.capture = Some(src);
        Ok(())
    }
}

#[allow(dead_code)]
fn noop() {}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_camera::hotplug::{DeviceEventSource, FakeEventSource};
    use namtor_camera::inventory::FakeInventory;
    use namtor_capture::frame::{Frame, PixFmt};
    use namtor_capture::source::{CaptureError, SourceCaps, Spectrum};
    use namtor_hwdb::nodes::V4l2Node;
    use namtor_hwdb::sysfs::UsbDevice;

    type OpenFn =
        Box<dyn FnMut(&DiscoveredCamera) -> Result<Box<dyn CaptureSource>, String> + Send>;

    struct StubSource {
        stopped: bool,
    }

    impl CaptureSource for StubSource {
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
            Ok(None)
        }
        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    fn mk_usb() -> UsbDevice {
        UsbDevice {
            sysfs_path: PathBuf::from("/sys/bus/usb/devices/test"),
            vid: 0x3277,
            pid: 0x0018,
            bcd_device: 0x0001,
            descriptors_path: PathBuf::from("/nonexistent"),
        }
    }

    fn mk_node(dev: &str, iface: u8, meta: bool) -> V4l2Node {
        V4l2Node {
            dev_path: PathBuf::from(dev),
            interface: iface,
            is_metadata: meta,
            name: format!("node {dev}"),
        }
    }

    fn mk_camera(dev: &str) -> DiscoveredCamera {
        DiscoveredCamera {
            ir_node: mk_node(dev, 3, false),
            metadata_node: Some(mk_node("/dev/video3", 3, true)),
            rgb_node: None,
            usb: mk_usb(),
            quirks_entry: None,
            width: 640,
            height: 360,
            fps: 30,
            is_internal: true,
        }
    }

    fn open_fn() -> OpenFn {
        Box::new(|_cam| Ok(Box::new(StubSource { stopped: false }) as Box<dyn CaptureSource>))
    }

    fn guard(cameras: Vec<DiscoveredCamera>) -> ReconcileGuard {
        ReconcileGuard::new(Box::new(FakeInventory::new(cameras)), None, None, open_fn())
    }

    #[test]
    fn prepare_capture_opens_from_inventory() {
        let mut g = guard(vec![mk_camera("/dev/video2")]);
        assert!(!g.capture_ready());
        g.prepare_capture().unwrap();
        assert!(g.capture_ready());
        assert_eq!(g.hotplug.selected_path(), Some(Path::new("/dev/video2")));
    }

    #[test]
    fn prepare_capture_errors_when_no_camera() {
        let mut g = guard(vec![]);
        let err = g.prepare_capture().unwrap_err();
        assert!(matches!(err, DaemonError::Capture(_)));
        assert!(!g.capture_ready());
    }

    #[test]
    fn remove_of_selected_closes_capture() {
        let mut g = guard(vec![mk_camera("/dev/video2")]);
        g.prepare_capture().unwrap();
        assert!(g.capture_ready());
        g.handle_device_event(DeviceEvent::Remove(mk_node("/dev/video2", 3, false)));
        assert!(!g.capture_ready());
        assert!(g.capture.is_none(), "capture dropped on removal");
        assert!(g.hotplug.reopen_needed());
    }

    #[test]
    fn remove_of_any_node_invalidates_conservatively() {
        let mut g = guard(vec![mk_camera("/dev/video2")]);
        g.prepare_capture().unwrap();
        assert!(g.capture_ready());
        g.handle_device_event(DeviceEvent::Remove(mk_node("/dev/video9", 0, false)));
        assert!(
            !g.capture_ready(),
            "any remove invalidates — the selected node cannot be distinguished from a sibling in udev ordering"
        );
        assert!(g.capture.is_none(), "capture closed on any remove");
        assert!(g.hotplug.reopen_needed());
    }

    #[test]
    fn fake_event_remove_add_remove_add_cycles() {
        let mut g = guard(vec![mk_camera("/dev/video2")]);
        g.prepare_capture().unwrap();
        let mut src = FakeEventSource::new(vec![
            DeviceEvent::Remove(mk_node("/dev/video2", 3, false)),
            DeviceEvent::Add(mk_node("/dev/video2", 3, false)),
            DeviceEvent::Remove(mk_node("/dev/video2", 3, false)),
            DeviceEvent::Add(mk_node("/dev/video2", 3, false)),
        ]);
        while let Some(ev) = src.next_event() {
            g.handle_device_event(ev);
        }
        assert!(
            g.hotplug.reopen_needed(),
            "Add does not clear reopen_needed; only mark_reopened does"
        );
        assert!(!g.capture_ready());
        g.prepare_capture().unwrap();
        assert!(g.capture_ready());
        assert!(!g.hotplug.reopen_needed());
    }

    #[test]
    fn suspend_closes_capture_and_resume_reopens_same_path() {
        let mut g = guard(vec![mk_camera("/dev/video2")]);
        g.prepare_capture().unwrap();
        g.handle_sleep_event(SleepEvent::Suspend);
        assert!(!g.capture_ready());
        assert!(g.capture.is_none(), "suspend closed capture");
        g.handle_sleep_event(SleepEvent::Resume);
        assert!(g.capture_ready(), "resume re-opened");
        assert_eq!(
            g.last_outcome(),
            Some(&ReconcileOutcome::Rediscovered {
                path: "/dev/video2".into()
            })
        );
    }

    #[test]
    fn suspend_then_resume_renumber_records_stale_node() {
        let pre = vec![mk_camera("/dev/video2")];
        let post = vec![mk_camera("/dev/video4")];
        let inv = SwitchingInventory::new(pre, post);
        let mut g = ReconcileGuard::new(Box::new(inv), None, None, open_fn());
        g.prepare_capture().unwrap();
        assert_eq!(g.hotplug.selected_path(), Some(Path::new("/dev/video2")));
        g.handle_sleep_event(SleepEvent::Suspend);
        g.handle_sleep_event(SleepEvent::Resume);
        assert!(g.capture_ready(), "re-opened on renumbered path");
        assert_eq!(
            g.last_outcome(),
            Some(&ReconcileOutcome::StaleNode {
                old: "/dev/video2".into(),
                new: "/dev/video4".into()
            })
        );
        assert_eq!(g.hotplug.selected_path(), Some(Path::new("/dev/video4")));
    }

    #[test]
    fn resume_with_missing_camera_records_missing_and_falls_back() {
        let pre = vec![mk_camera("/dev/video2")];
        let inv = SwitchingInventory::new(pre, vec![]);
        let mut g = ReconcileGuard::new(Box::new(inv), None, None, open_fn());
        g.prepare_capture().unwrap();
        g.handle_sleep_event(SleepEvent::Suspend);
        g.handle_sleep_event(SleepEvent::Resume);
        assert!(!g.capture_ready(), "no camera after resume");
        assert!(g.capture.is_none());
        assert_eq!(g.last_outcome(), Some(&ReconcileOutcome::MissingCamera));
        let err = g.prepare_capture().unwrap_err();
        assert!(matches!(err, DaemonError::Capture(_)));
    }

    /// Inventory that returns `pre` for the first `enumerate` call and `post`
    /// for every call after — simulates a renumber across suspend/resume.
    struct SwitchingInventory {
        pre: Vec<DiscoveredCamera>,
        post: Vec<DiscoveredCamera>,
        first_taken: std::cell::Cell<bool>,
    }

    impl SwitchingInventory {
        fn new(pre: Vec<DiscoveredCamera>, post: Vec<DiscoveredCamera>) -> Self {
            Self {
                pre,
                post,
                first_taken: std::cell::Cell::new(false),
            }
        }
    }

    impl CameraInventory for SwitchingInventory {
        fn enumerate(&self) -> Result<Vec<DiscoveredCamera>, String> {
            if self.first_taken.get() {
                Ok(self.post.clone())
            } else {
                self.first_taken.set(true);
                Ok(self.pre.clone())
            }
        }
    }
}

/// Test-only fakes shared by the emitter tests in this crate (on/off cycle,
/// watchdog, and the daemon-level warm-window test).
#[cfg(test)]
pub(crate) mod emitter_test_support {
    use super::*;
    use namtor_uvc::probe::XuError;
    use namtor_uvc::xu::Query;
    use std::sync::{Arc, Mutex};

    pub const PAYLOAD_ON: [u8; 9] = [0x01, 0x03, 0x02, 0, 0, 0, 0, 0, 0];
    pub const PAYLOAD_OFF: [u8; 9] = [0x01, 0x03, 0x01, 0, 0, 0, 0, 0, 0];

    pub struct FakeInner {
        pub current: Vec<u8>,
        pub writes: Vec<Vec<u8>>,
        /// Every `SetCur` payload attempted, successful or not — lets tests
        /// observe that a turn-on was *attempted* even when it failed.
        pub attempts: Vec<Vec<u8>>,
        pub fail_sets: bool,
        /// When set, a `SetCur` with this payload is **applied and then
        /// reported as failed** — the model for a control transfer that
        /// errors after the device may have partially taken the value.
        pub fail_after_apply: Option<Vec<u8>>,
        /// When true, a `SetCur` with the off payload fails (and does not
        /// apply).
        pub fail_off: bool,
    }

    /// Fake XU transport with one control at unit 4, selector 6. Clones share
    /// the device state, so the test keeps a handle while the source owns one.
    #[derive(Clone)]
    pub struct FakeDev {
        pub(crate) inner: Arc<Mutex<FakeInner>>,
    }

    impl FakeDev {
        pub fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(FakeInner {
                    current: PAYLOAD_OFF.to_vec(),
                    writes: Vec::new(),
                    attempts: Vec::new(),
                    fail_sets: false,
                    fail_after_apply: None,
                    fail_off: false,
                })),
            }
        }

        pub fn set_fail_sets(&self, fail: bool) {
            self.inner.lock().unwrap().fail_sets = fail;
        }

        /// Model a control transfer that errors after the device may have
        /// taken the value.
        pub fn set_fail_after_apply(&self, payload: Option<Vec<u8>>) {
            self.inner.lock().unwrap().fail_after_apply = payload;
        }

        pub fn set_fail_off(&self, fail: bool) {
            self.inner.lock().unwrap().fail_off = fail;
        }

        /// Number of `SetCur` attempts with the on payload (any outcome).
        pub fn on_attempts(&self) -> usize {
            self.inner
                .lock()
                .unwrap()
                .attempts
                .iter()
                .filter(|w| w.as_slice() == PAYLOAD_ON)
                .count()
        }

        /// Number of `SetCur` attempts of any payload (any outcome).
        pub fn attempts_total(&self) -> usize {
            self.inner.lock().unwrap().attempts.len()
        }

        pub fn current(&self) -> Vec<u8> {
            self.inner.lock().unwrap().current.clone()
        }

        /// Number of times `payload_on` was written.
        pub fn on_writes(&self) -> usize {
            self.inner
                .lock()
                .unwrap()
                .writes
                .iter()
                .filter(|w| w.as_slice() == PAYLOAD_ON)
                .count()
        }
    }

    impl XuTransport for FakeDev {
        fn query(
            &self,
            unit: u8,
            selector: u8,
            query: Query,
            buf: &mut [u8],
        ) -> Result<(), XuError> {
            if (unit, selector) != (4, 6) {
                return Err(XuError::Ioctl("ENOENT".into()));
            }
            let mut inner = self.inner.lock().unwrap();
            match query {
                Query::GetLen => {
                    buf[0] = 9;
                }
                Query::GetInfo => buf[0] = 0b11,
                Query::GetCur => buf.copy_from_slice(&inner.current),
                Query::SetCur => {
                    inner.attempts.push(buf.to_vec());
                    if inner.fail_sets {
                        return Err(XuError::Ioctl("EIO".into()));
                    }
                    if inner.fail_off && buf == PAYLOAD_OFF {
                        return Err(XuError::Ioctl("EIO-off".into()));
                    }
                    if inner.fail_after_apply.as_deref() == Some(&buf[..]) {
                        // Apply, then report failure: the device state is now
                        // ambiguous from the writer's point of view.
                        inner.current = buf.to_vec();
                        return Err(XuError::Ioctl("EIO-partial".into()));
                    }
                    inner.current = buf.to_vec();
                    inner.writes.push(buf.to_vec());
                }
                _ => return Err(XuError::Ioctl("unsupported".into())),
            }
            Ok(())
        }
    }

    pub fn msxu_cfg(idle_off_ms: u32) -> EmitterCfg {
        EmitterCfg {
            method: namtor_hwdb::quirks::EmitterMethod::MsxuMode,
            guid: Some("0f3f95dc-2632-4c4e-92c9-a04782f43bc8".into()),
            vc_interface: Some(2),
            unit: Some(4),
            selector: Some(6),
            length: Some(9),
            payload_on: PAYLOAD_ON.to_vec(),
            payload_off: PAYLOAD_OFF.to_vec(),
            mode: Some(2),
            strobe: None,
            idle: None,
            lifecycle: Some(namtor_hwdb::quirks::LifecycleCfg { idle_off_ms }),
        }
    }

    /// A production-shaped `EmitterSource` over the fake device, armed like
    /// `activate_emitter` does it. For emitter tests across this crate.
    pub(crate) fn armed_test_source(
        dev: &FakeDev,
        idle_off_ms: u32,
        cooldown_ms: u32,
        clock: Box<dyn Clock + Send + Sync>,
        poll: Duration,
    ) -> Box<dyn CaptureSource> {
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = msxu_cfg(idle_off_ms);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let guard = EmitterGuard::new(
            xu,
            Some(cfg),
            outcome,
            idle_off_ms,
            cooldown_ms,
            clock,
            poll,
        )
        .expect("armed guard with live watchdog");
        let caps = namtor_capture::source::SourceCaps {
            spectrum: namtor_capture::source::Spectrum::Ir,
            format: namtor_capture::frame::PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let streamer = EndlessTestStreamer;
        let src = IrUvc::new(streamer, namtor_capture::ir_uvc::ParityPolicy, caps);
        Box::new(EmitterSource::new(src, guard))
    }

    /// A streamer that always has the next frame (never errors, never ends).
    pub(crate) struct EndlessTestStreamer;

    impl namtor_capture::ir_uvc::Streamer for EndlessTestStreamer {
        fn next_raw(
            &mut self,
        ) -> Result<namtor_capture::ir_uvc::RawFrame, namtor_capture::source::CaptureError>
        {
            Ok(namtor_capture::ir_uvc::RawFrame {
                data: vec![0u8; 4096],
                ts: std::time::Duration::ZERO,
                sof: None,
                frame_index: 0,
            })
        }
    }
}

/// Deterministic regressions for when the emitter is on (issues #30, #46).
///
/// Everything runs on [`MockClock`] and a fake XU transport: no sleeping, no
/// device. The device state (`FakeDev::current`) is the source of truth —
/// every "emitter is on/off" assertion reads the control back.
#[cfg(test)]
mod emitter_cycle_tests {
    use super::emitter_test_support::{FakeDev, PAYLOAD_OFF, PAYLOAD_ON};
    use super::*;
    use crate::lifecycle::MockClock;
    use namtor_capture::frame::PixFmt;
    use namtor_capture::ir_uvc::{RawFrame, Streamer};
    use namtor_capture::source::{CaptureError, SourceCaps, Spectrum};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Watchdog poll so large that a real watchdog thread sleeps through a
    /// mock test once it has looked for the first time; drop notifies it to
    /// exit.
    const DORMANT_POLL: Duration = Duration::from_secs(60);

    /// A watchdog thread that never looks: it waits to be shut down. With it
    /// a test alone says when the watchdog wakes ([`watchdog_wakes`]). The
    /// real thread looks once as soon as it runs, which is whenever the
    /// scheduler gets round to it — after the test has moved the clock, on a
    /// bad day, and then it acts on a time the test meant for something
    /// else.
    fn dormant_watchdog(
        shared: SharedLock<FakeDev>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new().spawn(move || {
            let mut s = lock_shared(&shared);
            while !s.shutdown {
                s = shared.1.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        })
    }

    /// Sensor ring model: the sensor captures continuously (one frame per
    /// [`Self::tick_sensor`]), the driver queues captures FIFO in the
    /// 4-deep ring, and DQBUF dequeues the oldest — the real dequeue order.
    /// Each frame carries its capture id in the payload (distinguishable
    /// content) and a freshness stamp: whether a control write had already
    /// landed when it was captured.
    #[derive(Clone)]
    struct RingStreamer {
        dev: FakeDev,
        inner: Arc<Mutex<RingInner>>,
    }

    struct RingInner {
        /// Control-write count at the last [`RingStreamer::rebaseline`]: a
        /// capture is fresh iff a control write landed after it (the attempts
        /// count grew since `baseline`).
        baseline: usize,
        next_id: u64,
        pending: VecDeque<(u64, bool)>,
        fresh_by_id: std::collections::HashMap<u64, bool>,
    }

    impl RingStreamer {
        fn new(dev: FakeDev) -> Self {
            let baseline = dev.attempts_total();
            Self {
                dev,
                inner: Arc::new(Mutex::new(RingInner {
                    baseline,
                    next_id: 0,
                    pending: VecDeque::new(),
                    fresh_by_id: std::collections::HashMap::new(),
                })),
            }
        }

        /// Re-anchor freshness: from here on, a capture is fresh iff a
        /// control write landed after it. Called immediately before the
        /// pre-write window, so the frames staged next are stamped stale.
        fn rebaseline(&self) {
            let baseline = self.dev.attempts_total();
            self.inner.lock().unwrap().baseline = baseline;
        }

        /// The sensor captures one frame *now*.
        fn tick_sensor(&self) {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            let fresh = self.dev.attempts_total() > inner.baseline;
            inner.fresh_by_id.insert(id, fresh);
            inner.pending.push_back((id, fresh));
        }

        /// Whether the frame with this payload was captured after the
        /// transition write.
        fn is_fresh(&self, data: &[u8]) -> bool {
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&data[..8]);
            let id = u64::from_le_bytes(id_bytes);
            self.inner.lock().unwrap().fresh_by_id[&id]
        }
    }

    impl Streamer for RingStreamer {
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            let mut inner = self.inner.lock().unwrap();
            let (id, _fresh) = match inner.pending.pop_front() {
                Some(pair) => pair,
                None => {
                    // The ring ran dry: the sensor captured exactly now.
                    let id = inner.next_id;
                    inner.next_id += 1;
                    let fresh = self.dev.attempts_total() > inner.baseline;
                    inner.fresh_by_id.insert(id, fresh);
                    (id, fresh)
                }
            };
            let mut data = vec![0u8; 4096];
            data[..8].copy_from_slice(&id.to_le_bytes());
            Ok(RawFrame {
                data,
                ts: Duration::from_millis(33 * id),
                sof: None,
                frame_index: id,
            })
        }
    }

    /// A streamer that always has the next frame, counting raw pulls through a
    /// shared counter so the test can compare pulls with frames handed out.
    struct EndlessStreamer {
        n: Arc<AtomicU64>,
    }

    impl EndlessStreamer {
        fn new() -> (Self, Arc<AtomicU64>) {
            let n = Arc::new(AtomicU64::new(0));
            (Self { n: n.clone() }, n)
        }
    }

    impl Streamer for EndlessStreamer {
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            let i = self.n.fetch_add(1, Ordering::SeqCst);
            Ok(RawFrame {
                data: vec![0u8; 4096],
                ts: Duration::from_millis(33 * i),
                sof: None,
                frame_index: i,
            })
        }
    }

    /// Mirrors production `arm_emitter`: apply the on payload first, then
    /// hand the transport to a guard whose cycle is anchored at `now`. Its
    /// watchdog is a [`dormant_watchdog`]. Returns the source and the
    /// streamer's raw-pull counter.
    fn armed_source(
        dev: &FakeDev,
        clock: MockClock,
    ) -> (
        EmitterSource<EndlessStreamer, namtor_capture::ir_uvc::ParityPolicy, FakeDev>,
        Arc<AtomicU64>,
    ) {
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(2000);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let guard = EmitterGuard::new_with_spawner(
            xu,
            Some(cfg),
            outcome,
            2000,
            DEFAULT_COOLDOWN_MS,
            Box::new(clock.clone()),
            DORMANT_POLL,
            dormant_watchdog,
        )
        .expect("armed guard");
        let caps = SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let (streamer, raws) = EndlessStreamer::new();
        let src = IrUvc::new(streamer, namtor_capture::ir_uvc::ParityPolicy, caps);
        (EmitterSource::new(src, guard), raws)
    }

    fn ms(m: u64) -> Duration {
        Duration::from_millis(m)
    }

    /// What the watchdog thread does when it wakes at the current mock time.
    /// The thread itself does not look in these tests (see
    /// [`dormant_watchdog`]).
    fn watchdog_wakes<S: Streamer, P: namtor_capture::ir_uvc::EmitterPolicy>(
        src: &EmitterSource<S, P, FakeDev>,
    ) {
        let _ = lock_shared(&src.emitter.shared).watchdog_step();
    }

    /// Issue #46: the emitter stays on for the whole measurement. A minute of
    /// frames at 30 fps sees no control write at all after the turn-on — the
    /// only flicker left is the firmware's own per-frame strobe. (Issue #30
    /// was the opposite failure: dark for good after 2 s. Its fix cycled the
    /// emitter off every 2 s, and each cycle cost the camera a stream
    /// blackout and an auto-exposure restart.)
    #[test]
    fn a_stream_never_darkens_while_frames_are_pulled() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();
        let writes_to_arm = dev.attempts_total();

        for _ in 0..1818 {
            clock.advance(ms(33));
            src.next_frame().unwrap();
            watchdog_wakes(&src);
        }

        assert_eq!(dev.current(), PAYLOAD_ON);
        assert_eq!(
            dev.attempts_total(),
            writes_to_arm,
            "the emitter control must not be written while frames are being pulled"
        );
    }

    /// The watchdog bounds how long the emitter stays on with nobody reading
    /// frames, so it counts from the last frame request, not from turn-on.
    #[test]
    fn the_watchdog_counts_from_the_last_frame_request_not_from_turn_on() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        clock.advance(ms(1500));
        src.next_frame().unwrap();

        // 2001 ms after the turn-on, 501 ms after the last request.
        clock.advance(ms(501));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "a frame was asked for 501 ms ago"
        );

        clock.advance(ms(1499));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "2000 ms without a request is still within the limit"
        );

        clock.advance(ms(1));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "nothing has asked for a frame for 2001 ms"
        );
    }

    /// Ending an idle window is the watchdog's alone. A pull that comes late
    /// and finds the emitter still lit keeps it: switching it off only to
    /// switch it on again 300 ms later would be the blink #46 removes.
    ///
    /// Only this test's thread looks at the clock ([`dormant_watchdog`]):
    /// with a real watchdog thread, one that first ran between the two lines
    /// below darkened the emitter and failed a test of the frame path.
    #[test]
    fn a_late_pull_does_not_blink_an_emitter_that_is_still_lit() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();
        let writes_to_arm = dev.attempts_total();

        // Past the idle limit, and the watchdog has not woken yet.
        clock.advance(ms(2001));
        src.next_frame().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON);
        assert_eq!(dev.attempts_total(), writes_to_arm, "no control write");

        // The pull was a request: waking now, the watchdog leaves it on.
        watchdog_wakes(&src);
        assert_eq!(dev.current(), PAYLOAD_ON);
    }

    /// A force-off write that fails must not disarm the watchdog: it retries
    /// on its next wake and darkens as soon as the device accepts a write.
    #[test]
    fn force_off_failure_keeps_retrying_until_it_succeeds() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        dev.set_fail_sets(true);
        clock.advance(ms(2001));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "the write failed, so the emitter is still lit"
        );

        dev.set_fail_sets(false);
        clock.advance(ms(50));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "the watchdog must retry the force-off instead of disarming"
        );
    }

    /// A turn-on write that fails fails closed (dark) and is retried after
    /// the cooldown, not abandoned for the rest of the session.
    #[test]
    fn turn_on_failure_retries_with_cooldown_pacing() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        clock.advance(ms(2001));
        watchdog_wakes(&src); // idle -> off, cooldown starts
        assert_eq!(dev.current(), PAYLOAD_OFF);

        dev.set_fail_sets(true);
        clock.advance(ms(300));
        src.next_frame().unwrap(); // rearm attempted, write fails
        assert_eq!(dev.current(), PAYLOAD_OFF, "failed turn-on stays dark");

        dev.set_fail_sets(false);
        clock.advance(ms(300));
        src.next_frame().unwrap(); // retry succeeds
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "a failed turn-on must be retried after the cooldown"
        );
    }

    /// Stop darkens; resume re-arms with a fresh window.
    #[test]
    fn stop_darkens_and_resume_rearms_with_a_fresh_window() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        clock.advance(ms(1000));
        src.next_frame().unwrap();
        src.stop();
        assert_eq!(dev.current(), PAYLOAD_OFF, "stop must darken the emitter");

        clock.advance(ms(5000));
        src.start().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON, "resume must re-arm");

        // Fresh window: the idle limit counts from the resume.
        clock.advance(ms(2000));
        watchdog_wakes(&src);
        assert_eq!(dev.current(), PAYLOAD_ON);
        clock.advance(ms(1));
        watchdog_wakes(&src);
        assert_eq!(dev.current(), PAYLOAD_OFF);
    }

    /// A stop whose force-off write fails leaves the emitter lit. Nothing
    /// reads frames any more, so the watchdog finishes the job, and a later
    /// resume lights the emitter again.
    #[test]
    fn a_failed_stop_is_finished_by_the_watchdog_and_resume_recovers() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        dev.set_fail_sets(true);
        clock.advance(ms(1500));
        src.stop();
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "the stop force-off failed, so the emitter is still lit"
        );

        dev.set_fail_sets(false);
        // The user sits on the Review screen.
        clock.advance(ms(3500));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "with the stream stopped nothing asks for frames: the watchdog darkens"
        );

        clock.advance(ms(300));
        src.start().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON, "resume must light it again");
    }

    /// The same failed stop, resumed before the watchdog has acted: the
    /// emitter is still lit and frames are about to be read, so the start
    /// writes nothing and counts as the request that keeps it on.
    #[test]
    fn resuming_after_a_failed_stop_carries_on_with_the_emitter_lit() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        dev.set_fail_sets(true);
        clock.advance(ms(1500));
        src.stop();
        assert_eq!(dev.current(), PAYLOAD_ON, "the stop force-off failed");
        dev.set_fail_sets(false);

        clock.advance(ms(400));
        let writes_before = dev.attempts_total();
        src.start().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON);
        assert_eq!(dev.attempts_total(), writes_before, "no double-arm");

        clock.advance(ms(2000));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "the idle limit counts from the start, not from before the stop"
        );
    }

    /// Dropping the guard is the final backstop: the emitter goes dark even
    /// if the stream was never stopped.
    #[test]
    fn drop_forces_the_emitter_off() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON);
        drop(src);
        assert_eq!(dev.current(), PAYLOAD_OFF, "Drop must darken the emitter");
    }

    /// The verify-readiness hook must not rewrite the control while the
    /// emitter is already on. The verification it announces is about to read
    /// frames, so it counts as a request: a verify that begins late in an
    /// unread window does not have the watchdog cut the light under it.
    #[test]
    fn ensure_illuminated_while_on_writes_nothing_and_counts_as_a_request() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();

        clock.advance(ms(1500));
        src.ensure_illuminated();
        assert_eq!(dev.on_writes(), 1, "no re-write while already on");

        // 2001 ms after the turn-on, 501 ms after the verify entry.
        clock.advance(ms(501));
        watchdog_wakes(&src);
        assert_eq!(dev.current(), PAYLOAD_ON);

        clock.advance(ms(1500));
        watchdog_wakes(&src);
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "a verify entry that is never followed by a pull does not hold the light"
        );
    }

    /// Frames queued in the V4L2 ring before a control write landed were
    /// captured in the previous illumination state. After a transition a
    /// **full ring drain** must run, so no pre-write frame reaches the
    /// pairing path — asserted here on distinguishable frame content, not on
    /// the implementation's own discard count. The ring model
    /// ([`RingStreamer`]) reproduces the worst case: the consumer stalls and
    /// all `RING_DEPTH` buffers hold pre-write frames when the watchdog's
    /// force-off lands. (A transition made on the frame path — a re-arm — is
    /// caught by the same counter diffing.)
    #[test]
    fn no_pre_write_frame_reaches_the_consumer_after_a_transition() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let streamer = RingStreamer::new(dev.clone());
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(2000);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let guard = EmitterGuard::new(
            xu,
            Some(cfg),
            outcome,
            2000,
            DEFAULT_COOLDOWN_MS,
            Box::new(clock.clone()),
            DORMANT_POLL,
        )
        .expect("armed guard with live watchdog");
        let caps = SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let mut src = EmitterSource::new(
            IrUvc::new(streamer.clone(), namtor_capture::ir_uvc::ParityPolicy, caps),
            guard,
        );
        src.start().unwrap();

        // Stream 60 frames at 30 fps. They are being read, so there is no
        // transition.
        for _ in 0..60 {
            clock.advance(ms(33));
            streamer.tick_sensor();
            src.next_frame().unwrap().unwrap();
        }

        // From here, a capture is fresh iff the next control write has
        // already landed — the frames staged next are pre-write (stale).
        streamer.rebaseline();
        let attempts_before = dev.attempts_total();

        // Consumer stall: capture `RING_DEPTH` frames without pulling — the
        // ring is now full of pre-write frames.
        for _ in 0..RING_DEPTH {
            streamer.tick_sensor();
        }

        // The stall outlasts the idle limit: the watchdog's force-off lands
        // while every ring buffer holds a pre-write frame.
        clock.advance(ms(2001));
        watchdog_wakes(&src);
        assert_eq!(
            dev.attempts_total(),
            attempts_before + 1,
            "precondition: the idle force-off write landed"
        );
        let frame = src.next_frame().unwrap().unwrap();
        assert!(
            streamer.is_fresh(&frame.data),
            "the first frame returned after a transition must have been captured \
             after the write landed, even when the full ring held pre-write frames (N1)"
        );

        // And every later frame is fresh too.
        for _ in 0..3 {
            clock.advance(ms(33));
            streamer.tick_sensor();
            let frame = src.next_frame().unwrap().unwrap();
            assert!(streamer.is_fresh(&frame.data));
        }
    }

    /// Where the drain is still needed: a control write that lands on a
    /// stream that is running. An open and a resume write the control before
    /// the stream starts and have nothing to drain; a re-arm on frame demand,
    /// after the watchdog darkened an emitter nobody read from, finds the
    /// ring full of frames from the dark.
    #[test]
    fn frames_from_before_a_re_arm_on_a_running_stream_are_not_handed_out() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let streamer = RingStreamer::new(dev.clone());
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(2000);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let guard = EmitterGuard::new_with_spawner(
            xu,
            Some(cfg),
            outcome,
            2000,
            DEFAULT_COOLDOWN_MS,
            Box::new(clock.clone()),
            DORMANT_POLL,
            dormant_watchdog,
        )
        .expect("armed guard");
        let caps = SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let mut src = EmitterSource::new(
            IrUvc::new(streamer.clone(), namtor_capture::ir_uvc::ParityPolicy, caps),
            guard,
        );
        src.start().unwrap();
        for _ in 0..10 {
            clock.advance(ms(33));
            streamer.tick_sensor();
            src.next_frame().unwrap().unwrap();
        }

        // Nobody reads: the watchdog darkens, and the cooldown passes.
        clock.advance(ms(2001));
        watchdog_wakes(&src);
        assert_eq!(dev.current(), PAYLOAD_OFF);
        clock.advance(ms(300));

        // The stream went on running in the dark and the ring is full.
        streamer.rebaseline();
        for _ in 0..RING_DEPTH {
            streamer.tick_sensor();
        }

        let frame = src.next_frame().unwrap().unwrap();
        assert_eq!(dev.current(), PAYLOAD_ON, "the pull lit the emitter again");
        assert!(
            streamer.is_fresh(&frame.data),
            "the frame handed out must have been captured after the re-arm"
        );
    }

    /// Issue #58: a quirk's idle limit was taken as written. 0 ended every
    /// window before its first frame could arrive, so the emitter flapped;
    /// a huge value left the watchdog with nothing to do.
    #[test]
    fn a_quirk_idle_limit_outside_the_range_is_corrected_and_said_so() {
        use namtor_hwdb::quirks::LifecycleCfg;

        let arm = |written: u32| {
            let dev = FakeDev::new();
            let clock = MockClock::new(Instant::now());
            let cfg = emitter_test_support::msxu_cfg(written);
            let mut used = None;
            let events = crate::log_capture::logged(|| {
                let guard = arm_emitter(
                    Box::new(SafeXu::new(dev.clone())),
                    &cfg,
                    Box::new(clock.clone()),
                    DORMANT_POLL,
                )
                .unwrap_or_else(|_| panic!("the fake emitter arms"));
                used = Some(guard.lock().cycle.idle_off_ms());
            });
            let warned = events
                .iter()
                .filter(|e| e.level == tracing::Level::WARN)
                .map(|e| format!("{} {}", e.message, e.fields))
                .collect::<Vec<_>>();
            (used.expect("armed"), warned)
        };

        for (written, expected) in [
            (0, LifecycleCfg::IDLE_OFF_MS_MIN),
            (u32::MAX, LifecycleCfg::IDLE_OFF_MS_MAX),
        ] {
            let (used, warned) = arm(written);
            assert_eq!(used, expected, "idle_off_ms = {written}");
            assert_eq!(warned.len(), 1, "one warning for {written}: {warned:?}");
            assert!(
                warned[0].contains("idle_off_ms")
                    && warned[0].contains(&format!("written={written}"))
                    && warned[0].contains(&format!("used={expected}")),
                "the warning says what was written and what is used: {warned:?}"
            );
        }

        let (used, warned) = arm(2000);
        assert_eq!(used, 2000);
        assert!(
            warned.is_empty(),
            "a value in range is not news: {warned:?}"
        );
    }

    /// An armed source whose watchdog thread lives until `end` is dropped,
    /// and then ends without having been told to.
    fn source_with_a_mortal_watchdog(
        dev: &FakeDev,
        clock: &MockClock,
    ) -> (
        EmitterSource<EndlessStreamer, namtor_capture::ir_uvc::ParityPolicy, FakeDev>,
        std::sync::mpsc::Sender<()>,
    ) {
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(2000);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let guard = EmitterGuard::new_with_spawner(
            xu,
            Some(cfg),
            outcome,
            2000,
            DEFAULT_COOLDOWN_MS,
            Box::new(clock.clone()),
            DORMANT_POLL,
            move |_shared| {
                std::thread::Builder::new().spawn(move || {
                    let _ = ended.recv();
                })
            },
        )
        .expect("armed guard");
        let caps = SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let (streamer, _raws) = EndlessStreamer::new();
        let src = IrUvc::new(streamer, namtor_capture::ir_uvc::ParityPolicy, caps);
        (EmitterSource::new(src, guard), end)
    }

    fn wait_for_the_watchdog_to_end<S: Streamer, P: namtor_capture::ir_uvc::EmitterPolicy>(
        src: &EmitterSource<S, P, FakeDev>,
    ) {
        let handle = src.emitter.watchdog.as_ref().expect("a watchdog thread");
        while !handle.is_finished() {
            std::thread::yield_now();
        }
    }

    /// Issue #59: since #46 the frame path only keeps an on-window open;
    /// ending one is the watchdog's alone. A watchdog thread that is gone
    /// would leave a capture that lights the emitter with nothing to darken
    /// it once the reading stops. The frame path notices, darkens, and the
    /// capture fails instead of running on unguarded.
    #[test]
    fn a_capture_whose_watchdog_has_ended_goes_dark_and_fails() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, end) = source_with_a_mortal_watchdog(&dev, &clock);
        src.start().unwrap();
        src.next_frame().unwrap().expect("a frame while guarded");
        assert_eq!(dev.current(), PAYLOAD_ON);

        drop(end);
        wait_for_the_watchdog_to_end(&src);

        assert!(
            src.next_frame().is_err(),
            "a pull without a watchdog must fail"
        );
        assert_eq!(dev.current(), PAYLOAD_OFF, "and leave the emitter dark");

        // It stays that way: nothing lights the emitter again.
        let on_writes = dev.on_attempts();
        clock.advance(ms(5000));
        assert!(src.next_frame().is_err());
        src.ensure_illuminated();
        assert!(src.next_frame().is_err());
        src.stop();
        assert!(src.start().is_err(), "nor may the capture be started again");
        assert_eq!(dev.on_attempts(), on_writes, "no turn-on was attempted");
        assert_eq!(dev.current(), PAYLOAD_OFF);
    }

    /// The force-off of an unguarded capture can fail like any other write.
    /// There is no watchdog left to retry it, so every later request does.
    #[test]
    fn an_unguarded_capture_keeps_trying_to_darken() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, end) = source_with_a_mortal_watchdog(&dev, &clock);
        src.start().unwrap();
        drop(end);
        wait_for_the_watchdog_to_end(&src);

        dev.set_fail_sets(true);
        assert!(src.next_frame().is_err());
        assert_eq!(dev.current(), PAYLOAD_ON, "the force-off write failed");

        dev.set_fail_sets(false);
        assert!(src.next_frame().is_err());
        assert_eq!(dev.current(), PAYLOAD_OFF, "the next request retried it");
    }

    fn forced_off_lines(events: &[crate::log_capture::Logged]) -> Vec<(tracing::Level, String)> {
        events
            .iter()
            .filter(|e| e.message.starts_with("emitter forced off"))
            .map(|e| (e.level, e.message.clone()))
            .collect()
    }

    /// How the window of every authentication ends, once nobody reads: not
    /// worth more than a line at info.
    #[test]
    fn an_unread_emitter_going_off_is_logged_at_info() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();
        src.next_frame().unwrap();

        let events = crate::log_capture::logged(|| {
            clock.advance(ms(2001));
            watchdog_wakes(&src);
        });

        assert_eq!(dev.current(), PAYLOAD_OFF);
        let lines = forced_off_lines(&events);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, tracing::Level::INFO);
        assert!(lines[0].1.contains("no frame requested"), "{lines:?}");
    }

    /// Issue #58: a frame that was asked for and never came is a camera
    /// that stopped delivering in the middle of a measurement. It used to
    /// read exactly like the line above.
    #[test]
    fn a_pull_that_never_returned_is_logged_louder_and_as_what_it_is() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        src.start().unwrap();
        src.next_frame().unwrap();

        // A pull begins, and the camera does not answer.
        let pull = src.emitter.frame_requested().expect("guarded");
        let events = crate::log_capture::logged(|| {
            clock.advance(ms(2001));
            watchdog_wakes(&src);
        });
        drop(pull);

        assert_eq!(dev.current(), PAYLOAD_OFF, "it is darkened all the same");
        let lines = forced_off_lines(&events);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, tracing::Level::WARN);
        assert!(lines[0].1.contains("has not returned"), "{lines:?}");
    }

    /// A pull that did return leaves nothing behind: the next expiry is an
    /// ordinary one again, also when the pull itself failed.
    #[test]
    fn a_pull_that_returned_is_not_held_against_the_next_expiry() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let (mut src, _raws) = armed_source(&dev, clock.clone());
        // Not started: the pull fails, and has returned for all that.
        assert!(src.next_frame().is_err());

        let events = crate::log_capture::logged(|| {
            clock.advance(ms(2001));
            watchdog_wakes(&src);
        });

        let lines = forced_off_lines(&events);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, tracing::Level::INFO);
    }
}

/// Regressions for the autonomous off-only watchdog thread (review B1 of
/// task 2, round 1): the idle limit must hold with **zero** `next_frame`
/// calls — during the 30 s warm window and while a frame pull is blocked —
/// and the background must never re-arm. The clock is real time unless a
/// test says otherwise; short real limits (300 ms) keep these fast.
#[cfg(test)]
mod emitter_watchdog_tests {
    use super::emitter_test_support::{armed_test_source, FakeDev, PAYLOAD_OFF, PAYLOAD_ON};
    use super::*;
    use namtor_capture::frame::PixFmt;
    use namtor_capture::ir_uvc::{RawFrame, Streamer};
    use namtor_capture::source::{CaptureError, SourceCaps, Spectrum};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Short real idle limit: it is enforced with normal scheduler/ioctl
    /// latency, not hard realtime, so a small one keeps tests fast.
    const IDLE_LIMIT_MS: u32 = 300;
    const FAST_POLL: Duration = Duration::from_millis(10);

    /// A streamer whose `next_raw` blocks until released — the model for a
    /// stalled capture / indefinitely blocked frame pull.
    struct BlockingStreamer {
        release: Arc<AtomicBool>,
    }

    impl Streamer for BlockingStreamer {
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(RawFrame {
                data: vec![0u8; 4096],
                ts: Duration::ZERO,
                sof: None,
                frame_index: 0,
            })
        }
    }

    /// Real-clock source with the reference 300 ms cooldown and a fast poll.
    fn armed_source_rt(dev: &FakeDev, idle_off_ms: u32) -> Box<dyn CaptureSource> {
        armed_test_source(
            dev,
            idle_off_ms,
            DEFAULT_COOLDOWN_MS,
            Box::new(SystemClock),
            FAST_POLL,
        )
    }

    /// Polls until `pred` holds, up to `timeout`. Returns whether it held.
    fn wait_for(timeout: Duration, pred: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    /// B1: with no frame pull at all — the daemon's Warming phase — the
    /// emitter must be forced off once the idle limit has passed.
    #[test]
    fn watchdog_forces_off_during_idle_warming_with_zero_frame_pulls() {
        let dev = FakeDev::new();
        let src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "the idle limit must be enforced with zero next_frame calls (review B1)"
        );
        drop(src);
    }

    /// Issue #46, with the watchdog thread running for real: frames being
    /// pulled keep the emitter on for many times the idle limit, and the
    /// control is not written once.
    ///
    /// The thread is the real one and wakes every millisecond; the time it
    /// reads is this test's. On the wall clock one stall of this thread
    /// between two pulls, as long as the limit, ended the window and failed
    /// the test for something the scheduler did. Here a pull is never more
    /// than a fifth of the limit behind, however long the test thread is
    /// kept waiting, and the end of the test shows that the watchdog was
    /// awake all along: once the pulls stop, it darkens.
    #[test]
    fn frame_demand_keeps_the_emitter_on_past_the_idle_limit() {
        use crate::lifecycle::MockClock;
        const LIMIT_MS: u32 = 500;
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let mut src = armed_test_source(
            &dev,
            LIMIT_MS,
            DEFAULT_COOLDOWN_MS,
            Box::new(clock.clone()),
            Duration::from_millis(1),
        );
        src.start().unwrap();
        let writes_to_arm = dev.attempts_total();

        // Twenty times the limit, a frame every fifth of it.
        for _ in 0..100 {
            clock.advance(Duration::from_millis(u64::from(LIMIT_MS) / 5));
            src.next_frame().unwrap();
            // Let the watchdog look at this moment too.
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(dev.current(), PAYLOAD_ON);
        assert_eq!(
            dev.attempts_total(),
            writes_to_arm,
            "the watchdog must leave the emitter alone while frames are being pulled"
        );

        clock.advance(Duration::from_millis(u64::from(LIMIT_MS) + 1));
        assert!(
            wait_for(Duration::from_secs(10), || dev.current() == PAYLOAD_OFF),
            "the watchdog thread was running all along: with the pulls over it darkens"
        );
        drop(src);
    }

    /// B1: after the watchdog forces off, the background must NEVER re-arm.
    /// Re-arm happens only on active frame demand (verify/start).
    #[test]
    fn watchdog_never_rearms_in_background() {
        let dev = FakeDev::new();
        let src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: the watchdog must force off (review B1)"
        );
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "the background must never re-arm without frame demand"
        );
        assert_eq!(
            dev.on_writes(),
            1,
            "no payload_on write may happen in the background"
        );
        drop(src);
    }

    /// B1: a frame pull blocked indefinitely (stalled capture) must not
    /// extend the on-state: the watchdog darkens while the pull is blocked.
    #[test]
    fn blocked_next_frame_does_not_delay_the_idle_limit() {
        let dev = FakeDev::new();
        let release = Arc::new(AtomicBool::new(false));
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(IDLE_LIMIT_MS);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        let guard = EmitterGuard::new(
            xu,
            Some(cfg),
            outcome,
            IDLE_LIMIT_MS,
            DEFAULT_COOLDOWN_MS,
            Box::new(SystemClock),
            FAST_POLL,
        )
        .expect("armed guard with live watchdog");
        let caps = SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        };
        let mut src = EmitterSource::new(
            IrUvc::new(
                BlockingStreamer {
                    release: release.clone(),
                },
                namtor_capture::ir_uvc::ParityPolicy,
                caps,
            ),
            guard,
        );
        src.start().unwrap();

        let puller = std::thread::spawn(move || {
            let _ = src.next_frame();
        });

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "the idle limit must hold while next_frame is blocked indefinitely (review B1)"
        );
        release.store(true, Ordering::SeqCst);
        puller.join().unwrap();
    }

    /// The verify-entry transition waits out the full cooldown instead of
    /// skipping it (review round-1 ruling): bounded wait, then a fresh
    /// on-window.
    #[test]
    fn ensure_on_waits_out_the_cooldown() {
        let dev = FakeDev::new();
        let mut src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off"
        );

        let t = Instant::now();
        src.ensure_illuminated();
        let elapsed = t.elapsed();
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "verify must end up in an illuminated window"
        );
        assert_eq!(dev.on_writes(), 2, "exactly one re-arm write");
        assert!(
            elapsed >= Duration::from_millis(150),
            "the full cooldown must be waited out, not skipped (waited {elapsed:?})"
        );
        assert!(
            elapsed <= Duration::from_secs(2),
            "the wait must be bounded (waited {elapsed:?})"
        );
        drop(src);
    }

    /// The resume transition honours the cooldown too: stop stamps the dark
    /// time, and an immediate start waits out the remainder.
    #[test]
    fn start_waits_out_the_cooldown_after_stop() {
        let dev = FakeDev::new();
        let mut src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off"
        );

        src.stop();
        assert_eq!(dev.current(), PAYLOAD_OFF);

        let t = Instant::now();
        src.start().unwrap();
        let elapsed = t.elapsed();
        assert_eq!(dev.current(), PAYLOAD_ON, "resume must re-arm");
        assert!(
            elapsed >= Duration::from_millis(150),
            "resume must wait out the remaining cooldown (waited {elapsed:?})"
        );
        assert!(
            elapsed <= Duration::from_secs(2),
            "the wait must be bounded (waited {elapsed:?})"
        );
        drop(src);
    }

    /// A failed ensure_on turn-on fails closed and is retried on later frame
    /// demand with cooldown pacing.
    #[test]
    fn ensure_on_write_failure_retries_with_cooldown_pacing() {
        let dev = FakeDev::new();
        let mut src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off"
        );

        dev.set_fail_sets(true);
        src.ensure_illuminated(); // waits the cooldown, then the write fails
        assert_eq!(dev.current(), PAYLOAD_OFF, "failed turn-on stays dark");

        dev.set_fail_sets(false);
        // The background never re-arms; the retry happens on frame demand,
        // paced by the cooldown the failed turn-on re-anchored.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(dev.on_writes() >= 2 && dev.current() == PAYLOAD_ON) {
            let _ = src.next_frame();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dev.on_writes() >= 2 && dev.current() == PAYLOAD_ON,
            "the failed turn-on must be retried on frame demand after the cooldown"
        );
        drop(src);
    }

    /// A watchdog force-off whose write fails must be retried (fail safe:
    /// keep trying until the device accepts the off payload).
    #[test]
    fn watchdog_retries_force_off_when_writes_fail() {
        let dev = FakeDev::new();
        let src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        dev.set_fail_sets(true);

        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "the write failed, so the emitter is still lit — and must stay retried"
        );

        dev.set_fail_sets(false);
        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "the watchdog must keep retrying the force-off until it succeeds"
        );
        drop(src);
    }

    /// A turn-on write that errors **after the device may have taken the
    /// value** (partial success) must not leave an ambiguous lit state: the
    /// guard force-offs immediately, so the emitter is dark even though the
    /// cycler recorded a failure.
    #[test]
    fn failed_turn_on_with_ambiguous_device_state_is_force_off_retried() {
        let dev = FakeDev::new();
        let mut src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off (device dark, cooldown running)"
        );

        // From now on, an on-write is applied and then reported as failed:
        // the device may be lit although the write "failed".
        dev.set_fail_after_apply(Some(PAYLOAD_ON.to_vec()));

        // Verify entry: waits out the cooldown, then the turn-on partially
        // applies (device lit, write reported failed). The guard must darken
        // before returning — the emitter may never be left lit-unknown.
        src.ensure_illuminated();
        assert!(
            dev.on_attempts() >= 2,
            "precondition: the turn-on was attempted (initial arm + re-arm)"
        );
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "an ambiguous failed turn-on must be force-off'd (fail closed)"
        );

        // Once writes work again, frame demand retries the turn-on.
        dev.set_fail_after_apply(None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(dev.on_writes() >= 2 && dev.current() == PAYLOAD_ON) {
            let _ = src.next_frame();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dev.on_writes() >= 2 && dev.current() == PAYLOAD_ON,
            "the failed turn-on must be retried on frame demand after the cooldown"
        );
        drop(src);
    }

    /// If the ambiguous failed turn-on cannot even be darkened (the off
    /// write fails too), the watchdog must treat the unknown state as
    /// lit — keep retrying the force-off until the device accepts it.
    #[test]
    fn unknown_state_after_failed_writes_is_enforced_by_the_watchdog() {
        let dev = FakeDev::new();
        let mut src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);

        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off"
        );

        // On-writes partially apply; off-writes fail outright.
        dev.set_fail_after_apply(Some(PAYLOAD_ON.to_vec()));
        dev.set_fail_off(true);

        // Frame demand triggers a turn-on that lights the device and reports
        // failure; the follow-up darken fails too -> unknown lit state. Pull
        // until that turn-on was actually attempted (cooldown elapsed).
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && dev.on_attempts() < 2 {
            let _ = src.next_frame();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dev.on_attempts() >= 2,
            "precondition: the ambiguous turn-on was attempted"
        );

        // Recover the device: now the watchdog must force the unknown state
        // off, even though the cycler believes it is in cooldown (dark).
        dev.set_fail_after_apply(None);
        dev.set_fail_off(false);
        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "an unknown lit state must be enforced by the watchdog (fail closed)"
        );
        drop(src);
    }

    /// Dropping the guard must shut the watchdog down and join it: a dropped
    /// guard's thread may never darken a later guard's window.
    #[test]
    fn drop_joins_the_watchdog_thread() {
        let dev = FakeDev::new();
        let src = armed_source_rt(&dev, IDLE_LIMIT_MS);
        assert_eq!(dev.current(), PAYLOAD_ON);
        assert!(
            wait_for(Duration::from_secs(2), || dev.current() == PAYLOAD_OFF),
            "precondition: watchdog force-off"
        );
        drop(src);

        // A fresh guard turns the emitter on; the dropped guard's thread must
        // be gone (joined), or it would see its own stale, long-idle window
        // and force the device off again within one poll interval.
        let dev2 = FakeDev::new();
        let src2 = armed_source_rt(&dev2, 60_000);
        assert_eq!(dev2.current(), PAYLOAD_ON);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            dev2.current(),
            PAYLOAD_ON,
            "a joined watchdog can never darken another guard's window"
        );
        drop(src2);
    }

    /// N2: `.spawn().ok()` used to silently drop the watchdog — the exact
    /// B1 gap (nothing darkens an emitter nobody reads from), invisibly. An activated
    /// guard whose watchdog thread cannot be spawned must fail closed:
    /// darken the lit emitter, then refuse the guard so the caller fails the
    /// capture open instead of degrading.
    #[test]
    fn failed_watchdog_spawn_forces_off_and_fails_the_guard() {
        let dev = FakeDev::new();
        let mut xu = Box::new(SafeXu::new(dev.clone()));
        let cfg = emitter_test_support::msxu_cfg(IDLE_LIMIT_MS);
        let outcome = {
            let mut ctrl = EmitterController::new(xu.as_mut(), &cfg);
            match ctrl.apply_on_gated(&EnvConsent) {
                Ok(ApplyOutcome::Activated) => {
                    ctrl.release_to_guard();
                    ApplyOutcome::Activated
                }
                Ok(other) => other,
                Err(e) => panic!("test arming failed: {e}"),
            }
        };
        assert_eq!(dev.current(), PAYLOAD_ON, "precondition: emitter lit");

        let r = EmitterGuard::new_with_spawner(
            xu,
            Some(cfg),
            outcome,
            IDLE_LIMIT_MS,
            DEFAULT_COOLDOWN_MS,
            Box::new(SystemClock),
            FAST_POLL,
            |_shared| Err(std::io::Error::other("thread spawn refused")),
        );
        let Err(err) = r else {
            panic!("a failed watchdog spawn must fail the guard");
        };
        assert!(
            err.contains("watchdog"),
            "the error must name the watchdog: {err}"
        );
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "fail closed: the lit emitter must be darkened before the guard fails"
        );
    }

    /// Skipped always-on/consent semantics are preserved: a non-activatable
    /// guard never needs a watchdog, so a broken spawner must not fail its
    /// construction (the emitter was never ours to control).
    #[test]
    fn failed_spawn_is_not_attempted_without_activation() {
        let dev = FakeDev::new();
        let r = EmitterGuard::new_with_spawner(
            Box::new(SafeXu::new(dev.clone())),
            None,
            ApplyOutcome::SkippedAlwaysOn,
            IDLE_LIMIT_MS,
            DEFAULT_COOLDOWN_MS,
            Box::new(SystemClock),
            FAST_POLL,
            |_shared| Err(std::io::Error::other("thread spawn refused")),
        );
        assert!(
            r.is_ok(),
            "a non-activatable guard needs no watchdog and must not fail: {:?}",
            r.err()
        );
    }
}

/// Opening a capture next to one that is running (issue #59).
#[cfg(test)]
mod open_order_tests {
    use super::emitter_test_support::{
        msxu_cfg, EndlessTestStreamer, FakeDev, PAYLOAD_OFF, PAYLOAD_ON,
    };
    use super::*;
    use crate::lifecycle::MockClock;
    use namtor_capture::frame::PixFmt;
    use namtor_capture::ir_uvc::{ParityPolicy, RawFrame, Streamer};
    use namtor_capture::source::{CaptureError, SourceCaps, Spectrum};

    /// Poll so long that the watchdog thread sleeps through the test.
    const DORMANT_POLL: Duration = Duration::from_secs(60);

    fn caps() -> SourceCaps {
        SourceCaps {
            spectrum: Spectrum::Ir,
            format: PixFmt::Grey8,
            width: 64,
            height: 64,
            fps: 30,
            has_metadata: false,
        }
    }

    fn busy() -> CaptureError {
        CaptureError::Busy("in use by another program (V4L2 VIDIOC_S_FMT returned EBUSY)".into())
    }

    /// One open of the camera whose emitter control is `dev`, the way the
    /// capture factory does it, with `stream` standing in for the V4L2 node.
    fn open<S: Streamer>(
        dev: &FakeDev,
        clock: &MockClock,
        stream: Result<S, CaptureError>,
    ) -> Result<EmitterSource<S, ParityPolicy, FakeDev>, crate::DaemonError> {
        let cfg = msxu_cfg(2000);
        open_capture(
            Path::new("/dev/video-test"),
            || stream,
            caps(),
            || {
                arm_emitter(
                    Box::new(SafeXu::new(dev.clone())),
                    &cfg,
                    Box::new(clock.clone()),
                    DORMANT_POLL,
                )
            },
            Some(&cfg),
        )
    }

    /// The regression: a PAM authentication, or a second `StartEnrollment`,
    /// that arrives while a scan is running opens the camera a second time.
    /// The driver refuses the stream, and the open used to have armed the
    /// emitter by then: off, on, and off again when its guard was dropped.
    /// The scan that was running went dark and stayed dark, because its own
    /// guard still believed the emitter on.
    #[test]
    fn a_second_open_that_fails_leaves_the_running_emitter_alone() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let mut running = open(&dev, &clock, Ok(EndlessTestStreamer)).expect("first open");
        running.next_frame().expect("a frame").expect("a frame");
        assert_eq!(dev.current(), PAYLOAD_ON, "precondition: the scan is lit");
        let writes = dev.attempts_total();

        let second = open::<EndlessTestStreamer>(&dev, &clock, Err(busy()));

        assert!(
            matches!(second, Err(crate::DaemonError::CameraBusy(_))),
            "the second open is refused as busy"
        );
        assert_eq!(
            dev.attempts_total(),
            writes,
            "an open that fails must not have written the emitter control"
        );
        assert_eq!(
            dev.current(),
            PAYLOAD_ON,
            "the emitter of the scan that is running must stay on"
        );
        running.next_frame().expect("a frame").expect("a frame");
        assert_eq!(dev.current(), PAYLOAD_ON);
        drop(running);
        assert_eq!(dev.current(), PAYLOAD_OFF, "its own end still darkens");
    }

    /// A stream that opens and then cannot be taken: the buffers are
    /// refused, as they are when the other holder got there in between.
    struct WillNotStart;

    impl Streamer for WillNotStart {
        fn take(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            Err(CaptureError::Busy(
                "in use by another program (V4L2 VIDIOC_REQBUFS returned EBUSY)".into(),
            ))
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            Err(CaptureError::NotStarted)
        }
    }

    #[test]
    fn a_stream_that_will_not_start_leaves_the_emitter_alone_too() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let running = open(&dev, &clock, Ok(EndlessTestStreamer)).expect("first open");
        let writes = dev.attempts_total();

        let second = open(&dev, &clock, Ok(WillNotStart));

        assert!(matches!(second, Err(crate::DaemonError::CameraBusy(_))));
        assert_eq!(dev.attempts_total(), writes);
        assert_eq!(dev.current(), PAYLOAD_ON);
        drop(running);
    }

    /// A stopped capture gives the camera up (the user is on the Review
    /// page), so an authentication can have it meanwhile. The scan is then
    /// saved or discarded while the authentication is still measuring: its
    /// guard is dropped, and the drop used to force the control off whatever
    /// the guard had last written. That is #59 from the other side.
    #[test]
    fn a_stopped_capture_that_ends_leaves_another_captures_emitter_alone() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let mut scan = open(&dev, &clock, Ok(EndlessTestStreamer)).expect("the scan");
        scan.next_frame().expect("a frame");
        scan.stop();
        assert_eq!(dev.current(), PAYLOAD_OFF, "a stopped scan is dark");

        let mut auth = open(&dev, &clock, Ok(EndlessTestStreamer)).expect("the authentication");
        auth.next_frame().expect("a frame");
        assert_eq!(dev.current(), PAYLOAD_ON);
        let writes = dev.attempts_total();

        drop(scan);

        assert_eq!(
            dev.attempts_total(),
            writes,
            "a capture that is dark already has nothing to switch off"
        );
        assert_eq!(dev.current(), PAYLOAD_ON);
        auth.next_frame().expect("a frame");
        drop(auth);
        assert_eq!(dev.current(), PAYLOAD_OFF);
    }

    /// A stream that can be taken while `free` says so, and is busy
    /// otherwise: the camera as a stopped capture finds it when another has
    /// taken it.
    struct Contended {
        free: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Streamer for Contended {
        fn take(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            if self.free.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err(busy())
            }
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            EndlessTestStreamer.next_raw()
        }
    }

    /// Resume while somebody else has the camera: refused by the stream,
    /// and so without a write to the control. Once the camera is free again
    /// the same capture resumes.
    #[test]
    fn a_resume_the_stream_refuses_writes_nothing_and_can_be_tried_again() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let free = std::sync::Arc::new(AtomicBool::new(true));
        let mut scan = open(&dev, &clock, Ok(Contended { free: free.clone() })).expect("open");
        scan.stop();
        clock.advance(Duration::from_secs(5));

        free.store(false, Ordering::SeqCst);
        let mut auth = open(&dev, &clock, Ok(EndlessTestStreamer)).expect("the authentication");
        let writes = dev.attempts_total();
        assert!(matches!(scan.start(), Err(CaptureError::Busy(_))));
        assert_eq!(dev.attempts_total(), writes, "a refused resume wrote");
        assert_eq!(dev.current(), PAYLOAD_ON);
        auth.next_frame().expect("a frame");
        drop(auth);

        free.store(true, Ordering::SeqCst);
        clock.advance(Duration::from_secs(1));
        scan.start().expect("the camera is free again");
        assert_eq!(dev.current(), PAYLOAD_ON);
        scan.next_frame().expect("a frame").expect("a frame");
    }

    // ---- Take the camera, light the emitter, start the stream ----

    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// A camera that writes down each step it is asked for together with
    /// what its emitter control held at that moment, counts the frames
    /// pulled from it, and can be told that its stream will not start.
    #[derive(Clone)]
    struct Stepwise {
        dev: FakeDev,
        steps: Arc<Mutex<Vec<String>>>,
        pulls: Arc<AtomicU64>,
        will_not_stream: Arc<AtomicBool>,
    }

    impl Stepwise {
        fn new(dev: &FakeDev) -> Self {
            Self {
                dev: dev.clone(),
                steps: Arc::default(),
                pulls: Arc::default(),
                will_not_stream: Arc::default(),
            }
        }

        fn note(&self, step: &str) {
            let emitter = if self.dev.current() == PAYLOAD_ON {
                "lit"
            } else {
                "dark"
            };
            self.steps
                .lock()
                .unwrap()
                .push(format!("{step}, emitter {emitter}"));
        }

        /// The steps since this was last asked.
        fn steps(&self) -> Vec<String> {
            std::mem::take(&mut *self.steps.lock().unwrap())
        }

        fn pulls(&self) -> u64 {
            self.pulls.load(Ordering::SeqCst)
        }
    }

    impl Streamer for Stepwise {
        fn take(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            self.note("take");
            Ok(())
        }
        fn stream_on(&mut self, _buffer_count: u32) -> Result<(), CaptureError> {
            self.note("stream on");
            if self.will_not_stream.load(Ordering::SeqCst) {
                return Err(CaptureError::Device("VIDIOC_STREAMON: ENOSPC".into()));
            }
            Ok(())
        }
        fn stop(&mut self) {
            self.note("stop");
        }
        fn next_raw(&mut self) -> Result<RawFrame, CaptureError> {
            self.pulls.fetch_add(1, Ordering::SeqCst);
            EndlessTestStreamer.next_raw()
        }
    }

    /// The order of an open. The camera is taken while nothing has been
    /// written, so a camera somebody else holds is never written to; the
    /// emitter is lit before the stream starts, so no frame is produced
    /// under the old light and the stream is not blanked by a mode switch
    /// in the middle of it (about 390 ms on the reference camera, which a
    /// stream-first open added to every authentication).
    #[test]
    fn an_open_takes_the_camera_lights_the_emitter_and_then_streams() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let camera = Stepwise::new(&dev);

        let mut capture = open(&dev, &clock, Ok(camera.clone())).expect("open");

        assert_eq!(
            camera.steps(),
            ["take, emitter dark", "stream on, emitter lit"]
        );
        // Every frame the stream delivers was captured after the turn-on,
        // so the first one pulled is the first one handed out.
        capture.next_frame().expect("a frame").expect("a frame");
        assert_eq!(camera.pulls(), 1, "nothing to drain after an open");
    }

    /// The camera was taken and the emitter lit, and then the stream does
    /// not start (no bandwidth on the bus, the device gone). Nobody will
    /// read frames under that light: it is forced off again before the open
    /// reports its failure, and the buffers are given back.
    #[test]
    fn an_open_whose_stream_will_not_start_leaves_the_emitter_dark_and_the_camera_free() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let camera = Stepwise::new(&dev);
        camera.will_not_stream.store(true, Ordering::SeqCst);

        let opened = open(&dev, &clock, Ok(camera.clone()));

        assert!(
            matches!(opened, Err(crate::DaemonError::Capture(ref m)) if m.contains("STREAMON")),
            "the open fails with the stream's error"
        );
        assert_eq!(dev.on_writes(), 1, "precondition: the emitter had been lit");
        assert_eq!(
            dev.current(),
            PAYLOAD_OFF,
            "and is dark when the open returns"
        );
        assert_eq!(
            camera.steps(),
            [
                "take, emitter dark",
                "stream on, emitter lit",
                "stop, emitter dark"
            ],
            "darkened first, then the camera given back"
        );
    }

    /// Resume is the same three steps, and the frames of the new stream are
    /// handed out from the first.
    #[test]
    fn a_resume_takes_the_camera_lights_the_emitter_and_then_streams() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let camera = Stepwise::new(&dev);
        let mut capture = open(&dev, &clock, Ok(camera.clone())).expect("open");
        capture.next_frame().expect("a frame");
        capture.stop();
        assert_eq!(dev.current(), PAYLOAD_OFF);
        clock.advance(Duration::from_secs(5));
        let _ = camera.steps();
        let pulled = camera.pulls();

        capture.start().expect("resume");

        assert_eq!(
            camera.steps(),
            ["take, emitter dark", "stream on, emitter lit"]
        );
        capture.next_frame().expect("a frame").expect("a frame");
        assert_eq!(
            camera.pulls() - pulled,
            1,
            "a stream that was started after the turn-on has nothing to drain"
        );
    }

    /// And a resume whose stream will not start ends dark, with the camera
    /// given back, and can be tried again.
    #[test]
    fn a_resume_whose_stream_will_not_start_goes_dark_again_and_can_be_tried_again() {
        let dev = FakeDev::new();
        let clock = MockClock::new(Instant::now());
        let camera = Stepwise::new(&dev);
        let mut capture = open(&dev, &clock, Ok(camera.clone())).expect("open");
        capture.stop();
        clock.advance(Duration::from_secs(5));
        let _ = camera.steps();

        camera.will_not_stream.store(true, Ordering::SeqCst);
        let on_writes = dev.on_writes();
        assert!(matches!(capture.start(), Err(CaptureError::Device(_))));
        assert_eq!(dev.on_writes(), on_writes + 1, "precondition: it was lit");
        assert_eq!(dev.current(), PAYLOAD_OFF, "dark when the resume returns");
        assert_eq!(
            camera.steps(),
            [
                "take, emitter dark",
                "stream on, emitter lit",
                "stop, emitter dark"
            ]
        );
        assert!(capture.next_frame().is_err(), "and not started");

        camera.will_not_stream.store(false, Ordering::SeqCst);
        clock.advance(Duration::from_secs(1));
        capture.start().expect("the stream starts now");
        assert_eq!(dev.current(), PAYLOAD_ON);
        capture.next_frame().expect("a frame").expect("a frame");
    }
}
