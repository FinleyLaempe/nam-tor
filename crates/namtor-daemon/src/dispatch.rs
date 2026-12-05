// SPDX-License-Identifier: GPL-3.0-only
//! Daemon dispatcher: bridges `LifecycleDispatch` to the `Daemon` + `VerifyEngine`.
//!
//! Wraps both in a single `Mutex` so the dispatcher satisfies `Send + Sync`
//! (the listener holds it behind `Arc`). On `Verify`, captures frame pairs
//! from the daemon's capture source, runs the verify engine, maps the outcome
//! to an `AuthReply`.
//!
//! Per-uid backoff (spec §8.4): before running the verify engine the
//! dispatcher consults [`BackoffStore::is_locked`]. A locked uid is refused
//! with [`Verdict::RateLimited`] without consuming the camera or worker. A
//! `NoMatch` advances the per-uid schedule and persists it; a `Match` resets
//! it. `Unavailable`/`Refused` are infrastructure outcomes and do not move
//! the schedule (a glitching camera must not lock a user out).
//!
//! The dispatcher also runs the settings app's recognition test (issue #51,
//! [`RecognitionTester`]): the same engine and the same capture lifecycle,
//! behind the same mutex, with none of the above. A test is not an
//! authentication and never touches the backoff store.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use namtor_capture::source::CaptureSource;
use namtor_proto::pam::{AuthBody, AuthPhase, AuthReply, Requester, StatusReply, Verdict};

use crate::backoff::BackoffStore;
use crate::daemon::Daemon;
use crate::lifecycle::{Clock, LcPhase};
use crate::listener::LifecycleDispatch;
use crate::recognition_test::{
    outcome_of, RecognitionOutcome, RecognitionTestError, RecognitionTester,
};
use crate::supervisor::WorkerSupervisor;
use crate::verify::{external_reason, VerifyDetail, VerifyEngine, VerifyOutcome};
use crate::DaemonError;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// Seam over [`VerifyEngine::verify`] so the dispatcher's backoff wiring can
/// be tested with a canned outcome instead of a real ONNX pipeline. The real
/// implementation is `impl VerifyRunner for VerifyEngine` below.
pub trait VerifyRunner: Send {
    fn run_verify(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyOutcome;

    /// The same verification, keeping the similarity behind the outcome.
    /// Only the recognition test asks for it (issue #51); a PAM request
    /// never does.
    fn run_verify_detailed(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyDetail;
}

impl VerifyRunner for VerifyEngine {
    fn run_verify(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyOutcome {
        self.verify(capture, target_uid, deadline)
    }

    fn run_verify_detailed(
        &mut self,
        capture: &mut dyn CaptureSource,
        target_uid: u32,
        deadline: Instant,
    ) -> VerifyDetail {
        self.verify_detailed(capture, target_uid, deadline)
    }
}

struct DispatchState<S: WorkerSupervisor, C: Clock, V: VerifyRunner> {
    daemon: Daemon<S, C>,
    verify: V,
    backoff: BackoffStore,
    /// When `Some`, the store is persisted here after every mutation so a
    /// daemon restart does not forgive an in-progress bruteforce. `None` is
    /// in-memory only (unit tests that exercise the wiring without disk).
    backoff_path: Option<PathBuf>,
    clock: C,
}

pub struct DaemonDispatcher<S: WorkerSupervisor, C: Clock, V: VerifyRunner> {
    state: Mutex<DispatchState<S, C, V>>,
    /// Out-of-band worker termination handle, recorded from the supervisor at
    /// spawn time. Used only when the mutex cannot be taken within the
    /// teardown deadline — the supervisor is unreachable behind a wedged
    /// lock, and teardown must not depend on it (issue #31).
    terminator: Option<crate::supervisor::WorkerTerminator>,
    /// Best-effort device cleanup for the out-of-band path (darken the IR
    /// emitter from its record when the capture cannot be closed). Runs
    /// *after* worker termination: it is synchronous device I/O with no
    /// hard bound, and a stalled cleanup must never delay the kill.
    emitter_cleanup: fn(),
}

/// Darken the emitter using the record the daemon wrote before arming it,
/// without going through the daemon state.
///
/// The fallback for a suspend that cannot take the dispatcher lock in time.
/// Best-effort by construction: a missing record means nothing was ever armed,
/// and `force_off_lib` verifies the XU control exists before writing, so a
/// stale record aimed at another device is a no-op rather than a stray write.
fn force_emitter_off_from_record() {
    use namtor_camera::emitter_state::EmitterState;
    let path = std::path::Path::new(namtor_camera::emitter_state::DEFAULT_PATH);
    let Ok(Some(state)) = EmitterState::read(path) else {
        return;
    };
    let device = state.resolve_device(std::path::Path::new("/sys"));
    let Ok(dev) = namtor_uvc::device::V4l2Device::open(&device) else {
        return;
    };
    let mut xu = namtor_uvc::probe::SafeXu::new(dev);
    // The same write `namtor emitter-off` performs after a SIGKILL. It probes
    // the control first, so a stale record pointing at another device is a
    // no-op rather than a stray write.
    match namtor_camera::emitter_off_cli::force_off_lib_raw(
        &mut xu,
        state.unit,
        state.selector,
        &state.payload_off,
    ) {
        Ok(()) => tracing::info!(device = %device.display(), "emitter forced off for suspend"),
        Err(e) => tracing::warn!(error = %e, "emitter force-off for suspend failed"),
    }
}

impl<S: WorkerSupervisor + Send, C: Clock + Send, V: VerifyRunner> DaemonDispatcher<S, C, V> {
    /// Close the auth capture and return the lifecycle to Cold, because the
    /// machine is about to suspend.
    ///
    /// The auth capture is opened by `prepare_for_auth` and stays open through
    /// the whole warm window — 30 s — until `release` or `tick` cools it. The
    /// daemon never listened for logind's `PrepareForSleep`, so closing a
    /// laptop lid right after an unlock suspended the machine with the IR
    /// emitter still armed. (The `ReconcileGuard` written to handle this was
    /// never constructed outside its own tests.) `Lifecycle::release` is
    /// infallible and forces Cold from any phase, so this is safe to call
    /// whatever the daemon was doing.
    pub fn release_for_suspend(&self) {
        // Bounded, because we are inside logind's delay window.
        //
        // `dispatch` holds this mutex across the blocking verify, and a verify
        // can stall indefinitely: `VERIFY_TIMEOUT` is only checked between
        // frames and a DQBUF on a camera that has stopped delivering — which
        // is what the start of a suspend causes — does not return. Blocking
        // here until that clears burns the whole `InhibitDelayMaxSec` (5 s by
        // default) and the machine then suspends with the emitter still lit,
        // which is the exact outcome this function exists to prevent.
        let deadline = std::time::Instant::now() + Duration::from_millis(750);
        loop {
            match self.state.try_lock() {
                Ok(mut st) => {
                    let was_open = st.daemon.capture_open();
                    if let Err(e) = st.daemon.release() {
                        tracing::warn!(error = %e, "release before suspend failed");
                    }
                    if was_open {
                        tracing::info!("auth capture closed for suspend; emitter off");
                    }
                    return;
                }
                // A poisoned lock still guards a capture that must be closed.
                Err(std::sync::TryLockError::Poisoned(p)) => {
                    let mut st = p.into_inner();
                    let _ = st.daemon.release();
                    return;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        // Could not take the lock in time. Darken the emitter anyway, without
        // it, from the record the daemon wrote before arming — the same route
        // `namtor emitter-off` takes after a SIGKILL. The capture stays open,
        // but an open capture in the dark is the safe half of the problem.
        tracing::warn!(
            "an authentication still held the dispatcher at suspend; forcing the emitter off directly"
        );
        force_emitter_off_from_record();
    }

    /// Build a dispatcher over the given daemon, verify runner, and backoff
    /// store. `backoff_path` enables atomic disk persistence after each
    /// mutation; pass `None` for an in-memory store.
    pub fn new(
        daemon: Daemon<S, C>,
        verify: V,
        backoff: BackoffStore,
        backoff_path: Option<PathBuf>,
        clock: C,
    ) -> Self {
        Self {
            state: Mutex::new(DispatchState {
                daemon,
                verify,
                backoff,
                backoff_path,
                clock,
            }),
            terminator: None,
            emitter_cleanup: force_emitter_off_from_record,
        }
    }

    /// Override the out-of-band device cleanup. Test-only: every test that
    /// reaches the out-of-band path must stub this so no test touches real
    /// emitter hardware through a stale `/run` record.
    #[cfg(test)]
    pub(crate) fn with_emitter_cleanup_for_test(mut self, cleanup: fn()) -> Self {
        self.emitter_cleanup = cleanup;
        self
    }

    /// Record the out-of-band worker termination handle (see
    /// [`crate::supervisor::WorkerTerminator`]). Taken from the supervisor
    /// at spawn time, before it moves behind the mutex. `None` (pidfd
    /// unavailable) is accepted; teardown then fails closed if the mutex is
    /// ever wedged.
    pub(crate) fn with_terminator(
        mut self,
        terminator: Option<crate::supervisor::WorkerTerminator>,
    ) -> Self {
        self.terminator = terminator;
        self
    }

    /// How long teardown waits for the dispatcher mutex before falling back
    /// to out-of-band worker termination. Same class as the suspend deadline
    /// in [`Self::release_for_suspend`]: a verify wedged in a never-returning
    /// DQBUF holds this mutex for an unbounded time and must not hang
    /// teardown.
    const LOCK_GRACE: Duration = Duration::from_millis(750);

    /// Deterministic, bounded teardown: close the capture and shut the worker
    /// down.
    ///
    /// Called explicitly on normal termination and on startup errors, so
    /// worker lifetime does not depend on whichever thread happens to drop
    /// the last `Arc` to the dispatcher (issue #31). The mutex is taken with
    /// a deadline: if it cannot be taken in time (wedged verify), the worker
    /// is terminated through the out-of-band spawn-time handle instead and
    /// the emitter is darkened from its record — never by waiting forever.
    ///
    /// # Errors
    /// When the mutex is wedged and no termination handle was recorded (the
    /// worker cannot be terminated from here — reported, not silently
    /// ignored), or when the worker survives SIGTERM *and* SIGKILL.
    pub fn shutdown(&self) -> Result<(), DaemonError> {
        let deadline = Instant::now() + Self::LOCK_GRACE;
        let mut state = loop {
            match self.state.try_lock() {
                Ok(state) => break state,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return self.shutdown_out_of_band();
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        // Terminate the worker FIRST, then close the capture. Device cleanup
        // (v4l2 ioctls in `release`) has no hard bound — a camera wedged by
        // the same event that wedged the verify must not postpone the kill.
        // The emitter stays lit at most by the worker's own bounded grace
        // window; the watchdog (2 s max-on) bounds the on-time independently.
        let worker = state.daemon.supervisor_mut().shutdown();
        if let Err(e) = state.daemon.release() {
            tracing::warn!(error = %e, "dispatcher shutdown: capture release failed");
        }
        worker
    }

    /// Teardown when the mutex could not be taken in time: the supervisor is
    /// unreachable behind the wedged lock, so the worker is terminated
    /// through the spawn-time handle.
    ///
    /// Ordering is worker-kill first, device cleanup second: the cleanup is
    /// synchronous device I/O without a hard bound, and worker termination
    /// is the bounded, must-not-delay step. Honest bounds: worker
    /// termination *is* bounded (grace + SIGKILL + reap); the device cleanup
    /// is best-effort and cannot be made hard-realtime from here.
    fn shutdown_out_of_band(&self) -> Result<(), DaemonError> {
        tracing::warn!(
            "dispatcher mutex not released within the teardown deadline; \
             terminating the worker out-of-band"
        );
        let worker = match &self.terminator {
            Some(terminator) => terminator.terminate(crate::supervisor::SHUTDOWN_GRACE),
            None => Err(DaemonError::State(
                "dispatcher mutex wedged and no worker termination handle \
                 available; the worker cannot be terminated from here"
                    .into(),
            )),
        };
        // Best-effort device cleanup, strictly after the kill: darken the IR
        // emitter from the record the daemon wrote before arming (the same
        // fallback `release_for_suspend` uses — the capture cannot be closed
        // from here). Never let a stalled device postpone the termination.
        (self.emitter_cleanup)();
        worker.map(|outcome| {
            tracing::info!(?outcome, "worker terminated out-of-band");
        })
    }
}

impl<S: WorkerSupervisor + Send, C: Clock + Send, V: VerifyRunner> LifecycleDispatch
    for DaemonDispatcher<S, C, V>
{
    fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| DaemonError::State("dispatcher mutex poisoned".into()))?;
        let req = Requester {
            uid: body.target_uid,
            label: "pam".into(),
        };

        match body.phase {
            AuthPhase::Prepare => {
                state.daemon.prepare_for_auth(req)?;
                Ok(AuthReply {
                    nonce: body.nonce,
                    verdict: Verdict::Unavailable,
                    score: 0.0,
                    reason: Some("prepare ack".into()),
                    // A phase ack, not a failure.
                    failure: None,
                })
            }
            AuthPhase::Verify => {
                let now = state.clock.now();

                // Backoff gate (spec §8.4): refuse a locked uid before
                // touching the camera or worker. A probe during lockout does
                // NOT extend the schedule — otherwise an attacker polling
                // while locked could keep widening the window forever.
                if state.backoff.is_locked(body.target_uid, now) {
                    tracing::debug!(
                        target: "namtor::journal",
                        target_uid = body.target_uid,
                        remaining_ms = state.backoff.remaining_ms(body.target_uid, now),
                        "backoff active"
                    );
                    return Ok(AuthReply {
                        nonce: body.nonce,
                        verdict: Verdict::RateLimited,
                        score: 0.0,
                        reason: Some("backoff active".into()),
                        failure: Some(namtor_proto::pam::FailureReason::RateLimited),
                    });
                }

                state.daemon.verify_start(req)?;
                let deadline = Instant::now() + VERIFY_TIMEOUT;
                let DispatchState {
                    daemon,
                    verify,
                    backoff,
                    backoff_path,
                    ..
                } = &mut *state;
                let outcome = if let Some(capture) = daemon.capture_mut() {
                    verify.run_verify(capture.as_mut(), body.target_uid, deadline)
                } else {
                    VerifyOutcome::unavailable("no capture source")
                };

                // Backoff bookkeeping: only genuine auth outcomes move the
                // schedule. Match resets; NoMatch advances. Unavailable/
                // Refused are infrastructure issues and must not lock out a
                // user whose camera glitched or whose rhost was set.
                let mut dirty = false;
                match outcome.verdict {
                    Verdict::Match => {
                        backoff.record_success(body.target_uid);
                        dirty = true;
                    }
                    Verdict::NoMatch => {
                        backoff.record_failure(body.target_uid, now);
                        dirty = true;
                    }
                    Verdict::Unavailable | Verdict::RateLimited | Verdict::Refused => {}
                }
                if dirty {
                    if let Some(p) = backoff_path.as_ref() {
                        if let Err(e) = backoff.save(p) {
                            tracing::warn!(error = %e, "backoff persist failed");
                        }
                    }
                }

                // Spec §8.3: the journal records the true reason at debug
                // level (gate name + scalar — not biometric data); the
                // AuthReply sent to PAM carries only the generic external
                // reason so a PAD veto is indistinguishable from NoMatch.
                tracing::debug!(
                    target: "namtor::journal",
                    target_uid = body.target_uid,
                    verdict = ?outcome.verdict,
                    score = outcome.score,
                    internal_reason = outcome.reason.as_deref().unwrap_or(""),
                    "verify outcome"
                );
                Ok(AuthReply {
                    nonce: body.nonce,
                    verdict: outcome.verdict,
                    score: outcome.score,
                    reason: external_reason(&outcome),
                    failure: crate::verify::failure_of(&outcome),
                })
            }
            AuthPhase::Release => {
                state.daemon.release()?;
                Ok(AuthReply {
                    nonce: body.nonce,
                    verdict: Verdict::Unavailable,
                    score: 0.0,
                    reason: Some("released".into()),
                    // A phase ack, not a failure.
                    failure: None,
                })
            }
        }
    }

    fn snapshot(&self) -> StatusReply {
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.daemon.snapshot()
    }

    /// Close a warm stream that nobody verified on within the warm timeout
    /// (spec §5.5.2, issue #64).
    ///
    /// Never waits for the lock. Whoever holds it is verifying or running a
    /// recognition test, for seconds, and neither is a stream left warm: the
    /// next tick looks again.
    fn tick(&self) {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            // A poisoned lock still guards a capture that must be closed.
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        let was_warming = state.daemon.phase() == LcPhase::Warming;
        state.daemon.tick();
        if was_warming && state.daemon.phase() == LcPhase::Cold {
            tracing::info!("warm stream not verified on within the warm timeout; capture closed");
        }
    }
}

impl<S: WorkerSupervisor + Send, C: Clock + Send, V: VerifyRunner> RecognitionTester
    for DaemonDispatcher<S, C, V>
{
    /// One verification for the settings app's recognition test (issue #51).
    ///
    /// The engine is the one `dispatch` verifies with and the camera is
    /// opened by the same factory, through the same lifecycle steps, so the
    /// result is what an authentication would have concluded just now. What
    /// differs is what surrounds it: the backoff store is neither consulted
    /// nor written, nothing is granted, and the capture is closed as soon as
    /// the engine returns.
    fn test_recognition(
        &self,
        target_uid: u32,
    ) -> Result<RecognitionOutcome, RecognitionTestError> {
        // Never wait for the lock. `dispatch` holds it across a verify, so
        // one that is taken means an authentication is using the camera.
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(RecognitionTestError::CameraBusy)
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(RecognitionTestError::Failed),
        };
        // Between a PAM Prepare and its Release the capture belongs to that
        // authentication, lock held or not.
        if state.daemon.phase() != LcPhase::Cold || state.daemon.capture_open() {
            return Err(RecognitionTestError::CameraBusy);
        }

        let DispatchState { daemon, verify, .. } = &mut *state;
        let req = Requester {
            uid: target_uid,
            label: "recognition-test".into(),
        };
        // From here on the capture is closed however this function is left.
        let session = TestCapture { daemon };
        session
            .daemon
            .prepare_for_auth(req.clone())
            .map_err(|e| match e {
                DaemonError::CameraBusy(_) => RecognitionTestError::CameraBusy,
                DaemonError::Capture(_) | DaemonError::State(_) => RecognitionTestError::NoCamera,
                _ => RecognitionTestError::Failed,
            })?;
        session
            .daemon
            .verify_start(req)
            .map_err(|_| RecognitionTestError::Failed)?;

        let deadline = Instant::now() + VERIFY_TIMEOUT;
        let detail = match session.daemon.capture_mut() {
            Some(capture) => verify.run_verify_detailed(capture.as_mut(), target_uid, deadline),
            None => return Err(RecognitionTestError::NoCamera),
        };
        drop(session);

        tracing::debug!(
            target: "namtor::journal",
            target_uid,
            verdict = ?detail.outcome.verdict,
            internal_reason = detail.outcome.reason.as_deref().unwrap_or(""),
            "recognition test outcome"
        );
        let told = outcome_of(&detail);
        if told.is_err() {
            // The caller is told one of four words; the journal gets the
            // engine's own reason, which names a fault and nothing about a
            // face (issue #74).
            tracing::warn!(
                target_uid,
                reason = detail.outcome.reason.as_deref().unwrap_or(""),
                "recognition test could not be completed"
            );
        }
        told
    }
}

/// The capture a recognition test opened. Dropping it stops the capture and
/// returns the lifecycle to cold, so the emitter is dark again on every way
/// out of the test, an early return and an unwinding engine included.
struct TestCapture<'a, S: WorkerSupervisor, C: Clock> {
    daemon: &'a mut Daemon<S, C>,
}

impl<S: WorkerSupervisor, C: Clock> Drop for TestCapture<'_, S, C> {
    fn drop(&mut self) {
        if let Err(e) = self.daemon.release() {
            tracing::warn!(error = %e, "release after a recognition test failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backoff::BackoffConfig;
    use crate::daemon::CaptureFactory;
    use crate::lifecycle::{LcPhase, MockClock};
    use crate::supervisor::MockSupervisor;
    use namtor_capture::frame::{Frame, PixFmt};
    use namtor_capture::source::{CaptureError, CaptureSource, SourceCaps, Spectrum};
    use namtor_proto::pam::AuthPhase;
    use namtor_proto::worker::{ModelSpec, Quant};
    use std::time::Instant;

    /// Test-only peek at the dispatcher's in-memory backoff remaining time.
    /// The lock window (`backoff_until`) is not persisted, so this is the only
    /// way to assert on the active lock from outside the dispatcher.
    fn backoff_remaining(
        disp: &DaemonDispatcher<MockSupervisor, MockClock, MockRunner>,
        uid: u32,
    ) -> u64 {
        let state = disp.state.lock().expect("dispatcher mutex");
        state.backoff.remaining_ms(uid, state.clock.now())
    }

    struct StubSource;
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
        fn stop(&mut self) {}
    }

    /// What a [`MockRunner`] was asked to do, readable after the runner has
    /// moved into the dispatcher.
    #[derive(Default)]
    struct RunnerCalls {
        plain: std::sync::atomic::AtomicUsize,
        detailed: std::sync::atomic::AtomicUsize,
        /// The deadline the last detailed call was given.
        detailed_deadline: Mutex<Option<Instant>>,
    }

    /// Returns a canned outcome on every call, so the dispatcher's backoff
    /// wiring can be exercised without a real ONNX pipeline.
    struct MockRunner {
        outcome: VerifyOutcome,
        /// What the detailed path reports beside the outcome.
        similarity: Option<f32>,
        threshold: f32,
        calls: std::sync::Arc<RunnerCalls>,
    }
    impl VerifyRunner for MockRunner {
        fn run_verify(
            &mut self,
            _capture: &mut dyn CaptureSource,
            _target_uid: u32,
            _deadline: Instant,
        ) -> VerifyOutcome {
            self.calls
                .plain
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.outcome.clone()
        }

        fn run_verify_detailed(
            &mut self,
            _capture: &mut dyn CaptureSource,
            _target_uid: u32,
            deadline: Instant,
        ) -> VerifyDetail {
            self.calls
                .detailed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.calls.detailed_deadline.lock().expect("calls") = Some(deadline);
            VerifyDetail {
                outcome: self.outcome.clone(),
                similarity: self.similarity,
                threshold: self.threshold,
            }
        }
    }

    fn models() -> Vec<ModelSpec> {
        vec![ModelSpec {
            id: "m".into(),
            quant: Quant::Fp32,
            sha256: [0; 32],
        }]
    }

    fn capture_factory() -> CaptureFactory {
        Box::new(|| Ok(Box::new(StubSource) as Box<dyn CaptureSource>))
    }

    fn verifier(outcome: VerifyOutcome) -> MockRunner {
        MockRunner {
            outcome,
            similarity: None,
            threshold: TEST_THRESHOLD,
            calls: std::sync::Arc::default(),
        }
    }

    /// The match threshold the mock engine reports (the one in issue #51's
    /// examples).
    const TEST_THRESHOLD: f32 = 0.36;

    fn body(uid: u32, phase: AuthPhase) -> AuthBody {
        AuthBody {
            nonce: [0; 16],
            target_uid: uid,
            phase,
            rhost: None,
            deadline_us: 5_000_000,
        }
    }

    fn cfg_small_max() -> BackoffConfig {
        BackoffConfig {
            base_ms: 1000,
            max_ms: 4_000,
            multiplier: 2.0,
        }
    }

    type Disp = DaemonDispatcher<MockSupervisor, MockClock, MockRunner>;

    /// Drive a full Prepare→Verify→Release cycle for `uid`. Advances the mock
    /// clock past any active lock window first, so repeated attempts in the
    /// same test each reach the verify engine (mirrors a real user retrying
    /// after the lockout expires). Returns the Verify-phase reply.
    fn attempt(disp: &Disp, clock: &MockClock, uid: u32) -> AuthReply {
        clock.advance(Duration::from_secs(3600));
        disp.dispatch(&body(uid, AuthPhase::Prepare)).unwrap();
        let reply = disp.dispatch(&body(uid, AuthPhase::Verify)).unwrap();
        disp.dispatch(&body(uid, AuthPhase::Release)).unwrap();
        reply
    }

    /// Prepare→Verify→Release with no clock advance. Use when the target uid
    /// has no active lock and the test asserts on instants relative to the
    /// unadvanced clock.
    fn attempt_fresh(disp: &Disp, uid: u32) -> AuthReply {
        disp.dispatch(&body(uid, AuthPhase::Prepare)).unwrap();
        let reply = disp.dispatch(&body(uid, AuthPhase::Verify)).unwrap();
        disp.dispatch(&body(uid, AuthPhase::Release)).unwrap();
        reply
    }

    fn build(outcome: VerifyOutcome) -> (Disp, MockClock) {
        let sup = MockSupervisor::new();
        let clock = MockClock::new(Instant::now());
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(outcome),
            BackoffStore::new(BackoffConfig::default()),
            None,
            clock.clone(),
        );
        (disp, clock)
    }

    /// Deterministic teardown (issue #31): `shutdown` must invoke the
    /// supervisor's shutdown exactly once per call, on the calling thread —
    /// not indirectly through a `Drop` racing whichever thread releases the
    /// last `Arc` to the dispatcher.
    #[test]
    fn shutdown_invokes_the_worker_supervisor_shutdown_per_call() {
        use crate::supervisor::ShutdownCountingSupervisor;
        use std::sync::atomic::Ordering;

        let sup = ShutdownCountingSupervisor::new();
        let counter = sup.shutdowns.clone();
        let clock = MockClock::new(Instant::now());
        let daemon =
            Daemon::new(sup, &models(), Duration::from_secs(30), clock.clone(), None).unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::no_match("none")),
            BackoffStore::new(BackoffConfig::default()),
            None,
            clock,
        );
        disp.shutdown().unwrap();
        disp.shutdown().unwrap();
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "each shutdown call must reach the worker supervisor"
        );
    }

    /// A verify wedged in a never-returning DQBUF holds the dispatcher mutex
    /// for an unbounded time. Teardown must still complete boundedly and the
    /// worker must still be terminated — through the out-of-band handle
    /// recorded at spawn, not through the lock.
    #[test]
    fn wedged_dispatch_lock_shuts_the_worker_down_boundedly_out_of_band() {
        use crate::supervisor::{ReapOnDrop, ShutdownCountingSupervisor, WorkerTerminator};
        use std::sync::atomic::Ordering;
        use std::sync::mpsc;
        use std::sync::Arc;

        // A real child, so out-of-band termination has something to kill.
        let child = ReapOnDrop::spawn(std::process::Command::new("sleep").arg("30"));
        let child_pid = child.pid();
        let terminator =
            WorkerTerminator::from_pid(child_pid).expect("pidfd for the spawned child");

        let sup = ShutdownCountingSupervisor::new();
        let counter = sup.shutdowns.clone();
        let clock = MockClock::new(Instant::now());
        let daemon =
            Daemon::new(sup, &models(), Duration::from_secs(30), clock.clone(), None).unwrap();
        let disp = Arc::new(
            DaemonDispatcher::new(
                daemon,
                verifier(VerifyOutcome::no_match("none")),
                BackoffStore::new(BackoffConfig::default()),
                None,
                clock,
            )
            .with_terminator(Some(terminator))
            // No test may touch real emitter hardware through a stale record.
            .with_emitter_cleanup_for_test(|| {}),
        );

        // Simulate the wedged verify: the mutex is held for the whole call.
        // The guard borrows through the Arc, so a clone can be moved into the
        // worker thread.
        let guard = disp.state.lock().unwrap();

        let (tx, rx) = mpsc::channel();
        let disp_for_worker = Arc::clone(&disp);
        let worker = std::thread::spawn(move || {
            let ok = disp_for_worker.shutdown().is_ok();
            let _ = tx.send(ok);
            ok
        });

        let ok = rx
            .recv_timeout(Duration::from_secs(6))
            .expect("shutdown must complete boundedly even with the mutex wedged");
        drop(guard);
        assert!(worker.join().expect("shutdown thread"), "join agrees");
        drop(disp);

        assert!(
            ok,
            "out-of-band teardown must succeed when the mutex is wedged"
        );
        // The supervisor behind the wedged lock was never reached; teardown
        // did not depend on it.
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "out-of-band teardown must not depend on the wedged lock"
        );
        // The worker is gone and reaped — no zombie left behind.
        assert!(
            std::fs::metadata(format!("/proc/{child_pid}")).is_err(),
            "worker must be terminated and reaped, not left as a zombie"
        );
    }

    /// Fail-closed: when the mutex is wedged *and* no termination handle was
    /// recorded, shutdown must report an error — never silently return while
    /// the worker keeps running.
    #[test]
    fn worker_is_reaped_before_potentially_blocking_device_cleanup() {
        use crate::supervisor::{ReapOnDrop, WorkerTerminator};
        use std::sync::atomic::{AtomicU32, Ordering};
        static PID: AtomicU32 = AtomicU32::new(0);
        fn cleanup() {
            let pid = PID.load(Ordering::SeqCst);
            assert!(pid > 0);
            assert!(
                std::fs::metadata(format!("/proc/{pid}")).is_err(),
                "device cleanup must not start before worker termination and reap"
            );
        }
        let child = ReapOnDrop::spawn(std::process::Command::new("sleep").arg("30"));
        PID.store(child.pid(), Ordering::SeqCst);
        let (disp, _) = build(VerifyOutcome::no_match("none"));
        let disp = disp
            .with_terminator(Some(WorkerTerminator::from_pid(child.pid()).unwrap()))
            .with_emitter_cleanup_for_test(cleanup);
        disp.shutdown_out_of_band().unwrap();
    }

    #[test]
    fn wedged_dispatch_lock_without_terminator_fails_closed() {
        use crate::supervisor::ShutdownCountingSupervisor;
        use std::sync::mpsc;
        use std::sync::Arc;

        let sup = ShutdownCountingSupervisor::new();
        let clock = MockClock::new(Instant::now());
        let daemon =
            Daemon::new(sup, &models(), Duration::from_secs(30), clock.clone(), None).unwrap();
        let disp = Arc::new(
            DaemonDispatcher::new(
                daemon,
                verifier(VerifyOutcome::no_match("none")),
                BackoffStore::new(BackoffConfig::default()),
                None,
                clock,
            )
            .with_emitter_cleanup_for_test(|| {}),
        );

        let guard = disp.state.lock().unwrap();

        let (tx, rx) = mpsc::channel();
        let disp_for_worker = Arc::clone(&disp);
        let worker = std::thread::spawn(move || {
            let err = disp_for_worker.shutdown().err().map(|e| e.to_string());
            let _ = tx.send(err);
        });

        let err = rx
            .recv_timeout(Duration::from_secs(6))
            .expect("shutdown must complete boundedly even with the mutex wedged")
            .expect("no terminator: shutdown must fail closed");
        drop(guard);
        let _ = worker.join();
        drop(disp);

        assert!(
            err.contains("termination handle"),
            "the error must name the missing termination handle: {err}"
        );
    }

    // Given a Prepare request, when dispatched, then the daemon acks with
    // Unavailable (backoff wiring does not interfere with the non-verify
    // phases).
    #[test]
    fn prepare_dispatches_to_daemon() {
        let (disp, clock) = build(VerifyOutcome::no_match("none"));
        let reply = disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();
        assert_eq!(reply.verdict, Verdict::Unavailable);
        let _ = clock;
    }

    // Given a locked uid, when a Verify is dispatched, then the reply is
    // RateLimited and the verify runner is never invoked.
    #[test]
    fn verify_returns_rate_limited_when_locked() {
        let sup = MockSupervisor::new();
        let clock = MockClock::new(Instant::now());
        let now = clock.now();
        let mut backoff = BackoffStore::new(BackoffConfig::default());
        backoff.record_failure(1000, now);
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        // A canned Match proves the runner was NOT called: the gate refuses
        // before reaching verify, so RateLimited is returned instead.
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::match_(0.9)),
            backoff,
            None,
            clock.clone(),
        );
        let reply = disp.dispatch(&body(1000, AuthPhase::Verify)).unwrap();
        assert_eq!(reply.verdict, Verdict::RateLimited);
        assert_eq!(reply.reason.as_deref(), Some("backoff active"));
    }

    // Given a Verify that returns NoMatch, when dispatched, then the per-uid
    // backoff is recorded AND persisted to disk so a daemon restart does not
    // forgive the attempt.
    #[test]
    fn no_match_records_failure_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let sup = MockSupervisor::new();
        let clock = MockClock::new(Instant::now());
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::no_match("no face")),
            BackoffStore::new(BackoffConfig::default()),
            Some(path.clone()),
            clock.clone(),
        );
        let reply = attempt_fresh(&disp, 1000);
        assert_eq!(reply.verdict, Verdict::NoMatch);
        // Persisted: attempts == 1 for uid 1000 (the durable signal; the lock
        // window itself is process-local and not persisted).
        let loaded = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        assert_eq!(loaded.attempts(1000), 1);
        assert!(path.exists(), "backoff file must be persisted");
    }

    // Given a persisted backoff from a prior daemon run, when a new dispatcher
    // loads it and a further NoMatch arrives, then the schedule continues from
    // the persisted attempt count (restart does not reset the bruteforce
    // defence).
    #[test]
    fn restart_continues_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let clock = MockClock::new(Instant::now());

        // First daemon run: two failures -> attempts == 2 -> 4000ms.
        let d1 = build_with_path(VerifyOutcome::no_match("no face"), &path, clock.clone());
        attempt(&d1, &clock, 1000);
        attempt(&d1, &clock, 1000);

        // Second daemon run: load persisted store, one more failure -> attempts == 3 -> 8000ms.
        let loaded = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        let d2 = build_with_loaded(
            VerifyOutcome::no_match("no face"),
            loaded,
            &path,
            clock.clone(),
        );
        attempt(&d2, &clock, 1000);

        // The 3rd failure (attempts == 3) produces an 8000ms in-memory lock,
        // proving the schedule continued from the persisted count rather than
        // restarting at 2000ms.
        assert_eq!(backoff_remaining(&d2, 1000), 8_000);
        let final_store = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        assert_eq!(final_store.attempts(1000), 3);
    }

    // Given a locked uid, when a Verify returns Match (after the lock
    // expires), then the per-uid backoff is reset and the persisted store
    // drops the uid.
    #[test]
    fn match_resets_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let clock = MockClock::new(Instant::now());
        let now = clock.now();

        let mut backoff = BackoffStore::new(BackoffConfig::default());
        backoff.record_failure(1000, now);
        backoff.save(&path).unwrap();

        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::match_(0.9)),
            backoff,
            Some(path.clone()),
            clock.clone(),
        );
        // `attempt` advances past the lock window so the gate lets verify run.
        let reply = attempt(&disp, &clock, 1000);
        assert_eq!(reply.verdict, Verdict::Match);

        let loaded = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        assert_eq!(loaded.attempts(1000), 0);
        assert!(!loaded.is_locked(1000, clock.now()));
    }

    // Given uid 1000 is locked, when a Verify for uid 1001 returns NoMatch,
    // then 1001 accrues its own failure while 1000's schedule is untouched
    // (backoff is per-uid, not global).
    #[test]
    fn per_uid_isolation_in_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let clock = MockClock::new(Instant::now());
        let now = clock.now();

        let mut backoff = BackoffStore::new(BackoffConfig::default());
        backoff.record_failure(1000, now);
        backoff.record_failure(1000, now); // 1000: attempts == 2 -> 4000ms
        backoff.save(&path).unwrap();

        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::no_match("no face")),
            backoff,
            Some(path.clone()),
            clock.clone(),
        );
        // 1001 fails — must NOT affect 1000. No clock advance: assert against
        // the original `now` so both uids' lock windows are comparable.
        let reply = attempt_fresh(&disp, 1001);
        assert_eq!(reply.verdict, Verdict::NoMatch);

        let loaded = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        assert_eq!(loaded.attempts(1000), 2);
        assert_eq!(loaded.attempts(1001), 1);
    }

    // Given many successive NoMatches, when the delay is observed, then it is
    // bounded by the configured max lockout.
    #[test]
    fn max_lockout_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let clock = MockClock::new(Instant::now());

        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::no_match("no face")),
            BackoffStore::new(cfg_small_max()),
            Some(path.clone()),
            clock.clone(),
        );
        for _ in 0..8 {
            attempt(&disp, &clock, 1000);
        }
        let remaining = backoff_remaining(&disp, 1000);
        assert!(
            remaining <= 4_000,
            "lockout must be bounded by max_ms (got {remaining})"
        );
        assert!(remaining > 0, "a failed attempt must produce a lock");
    }

    // Given a Verify that returns Unavailable, when dispatched, then the
    // backoff schedule does NOT advance (infrastructure failure must not lock
    // out a user).
    #[test]
    fn unavailable_does_not_advance_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backoff.json");
        let clock = MockClock::new(Instant::now());

        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            verifier(VerifyOutcome::unavailable("store error")),
            BackoffStore::new(BackoffConfig::default()),
            Some(path.clone()),
            clock.clone(),
        );
        let reply = attempt_fresh(&disp, 1000);
        assert_eq!(reply.verdict, Verdict::Unavailable);
        let loaded = BackoffStore::load(&path, BackoffConfig::default()).unwrap();
        assert_eq!(loaded.remaining_ms(1000, clock.now()), 0);
        assert!(!loaded.is_locked(1000, clock.now()));
    }

    // Smoke: a Prepare drives the daemon to Warming (backoff wiring is
    // verify-only).
    #[test]
    fn prepare_advances_to_warming() {
        let sup = MockSupervisor::new();
        let clock = MockClock::new(Instant::now());
        let mut daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock,
            Some(capture_factory()),
        )
        .unwrap();
        let req = Requester {
            uid: 1000,
            label: "pam".into(),
        };
        daemon.prepare_for_auth(req).unwrap();
        assert_eq!(daemon.phase(), LcPhase::Warming);
    }

    /// Build a dispatcher backed by a fresh on-disk backoff store at `path`.
    fn build_with_path(outcome: VerifyOutcome, path: &std::path::Path, clock: MockClock) -> Disp {
        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        DaemonDispatcher::new(
            daemon,
            verifier(outcome),
            BackoffStore::new(BackoffConfig::default()),
            Some(path.to_path_buf()),
            clock,
        )
    }

    /// Build a dispatcher backed by a pre-loaded backoff store persisted at
    /// `path`.
    fn build_with_loaded(
        outcome: VerifyOutcome,
        loaded: BackoffStore,
        path: &std::path::Path,
        clock: MockClock,
    ) -> Disp {
        let sup = MockSupervisor::new();
        let daemon = Daemon::new(
            sup,
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(capture_factory()),
        )
        .unwrap();
        DaemonDispatcher::new(
            daemon,
            verifier(outcome),
            loaded,
            Some(path.to_path_buf()),
            clock,
        )
    }

    // --- suspend -------------------------------------------------------------

    /// A suspend during the warm window must close the auth capture and return
    /// the lifecycle to Cold.
    ///
    /// The capture stays open for up to 30 s after `prepare_for_auth`, and the
    /// daemon never listened for `PrepareForSleep`, so closing a lid right
    /// after an unlock suspended the machine with the IR emitter armed.
    #[test]
    fn release_for_suspend_closes_a_warm_capture() {
        let (disp, _clock) = build(VerifyOutcome::no_match("none"));
        {
            let mut st = disp.state.lock().unwrap();
            st.daemon
                .prepare_for_auth(Requester {
                    uid: 1000,
                    label: "pam".into(),
                })
                .unwrap();
            assert!(st.daemon.capture_open(), "prepare opens the capture");
            assert_eq!(st.daemon.phase(), LcPhase::Warming);
        }

        disp.release_for_suspend();

        let st = disp.state.lock().unwrap();
        assert!(!st.daemon.capture_open(), "suspend must close the capture");
        assert_eq!(st.daemon.phase(), LcPhase::Cold);
    }

    /// Mid-verification is the worst case, and must be handled the same way.
    #[test]
    fn release_for_suspend_closes_a_capture_mid_verification() {
        let (disp, _clock) = build(VerifyOutcome::no_match("none"));
        {
            let mut st = disp.state.lock().unwrap();
            let req = Requester {
                uid: 1000,
                label: "pam".into(),
            };
            st.daemon.prepare_for_auth(req.clone()).unwrap();
            st.daemon.verify_start(req).unwrap();
            assert_eq!(st.daemon.phase(), LcPhase::Verifying);
        }
        disp.release_for_suspend();
        let st = disp.state.lock().unwrap();
        assert!(!st.daemon.capture_open());
        assert_eq!(st.daemon.phase(), LcPhase::Cold);
    }

    /// With nothing open, a suspend is a harmless no-op.
    #[test]
    fn release_for_suspend_with_no_capture_is_a_noop() {
        let (disp, _clock) = build(VerifyOutcome::no_match("none"));
        disp.release_for_suspend();
        let st = disp.state.lock().unwrap();
        assert!(!st.daemon.capture_open());
        assert_eq!(st.daemon.phase(), LcPhase::Cold);
    }

    /// A suspend must not block indefinitely on an authentication.
    ///
    /// `dispatch` holds the dispatcher mutex across the blocking verify, and a
    /// verify can stall for as long as a camera withholds a frame — which is
    /// what the start of a suspend causes. Waiting for it burns logind's whole
    /// delay window (5 s by default) and the machine then suspends with the
    /// emitter still lit, which is the outcome the handler exists to prevent.
    #[test]
    fn release_for_suspend_gives_up_rather_than_waiting_out_the_inhibitor() {
        let (disp, _clock) = build(VerifyOutcome::no_match("none"));

        // Hold the lock, as an in-flight verify would.
        let held = disp.state.lock().expect("lock");

        let start = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| disp.release_for_suspend());
        });
        let waited = start.elapsed();

        drop(held);
        assert!(
            waited < Duration::from_secs(3),
            "gave up after {waited:?}; logind's default InhibitDelayMaxSec is 5s, \
             and cancel_all_sessions still has to run after this"
        );
    }

    /// With the lock free it takes the normal path and closes the capture.
    #[test]
    fn release_for_suspend_takes_the_lock_when_it_is_free() {
        let (disp, _clock) = build(VerifyOutcome::no_match("none"));
        {
            let mut st = disp.state.lock().unwrap();
            st.daemon
                .prepare_for_auth(Requester {
                    uid: 1000,
                    label: "pam".into(),
                })
                .unwrap();
            assert!(st.daemon.capture_open());
        }
        disp.release_for_suspend();
        let st = disp.state.lock().unwrap();
        assert!(!st.daemon.capture_open());
        assert_eq!(st.daemon.phase(), LcPhase::Cold);
    }
    // --- recognition test (issue #51) -----------------------------------------

    use crate::recognition_test::{TestLiveness, TestVerdict};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// What happened to the captures a factory handed out.
    #[derive(Default)]
    struct CaptureLog {
        opened: AtomicUsize,
        illuminated: AtomicUsize,
        stopped: AtomicUsize,
        dropped: AtomicUsize,
    }

    impl CaptureLog {
        fn count(counter: &AtomicUsize) -> usize {
            counter.load(Ordering::SeqCst)
        }
    }

    struct LoggedSource(Arc<CaptureLog>);

    impl CaptureSource for LoggedSource {
        fn caps(&self) -> SourceCaps {
            StubSource.caps()
        }
        fn start(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
            Ok(None)
        }
        fn stop(&mut self) {
            self.0.stopped.fetch_add(1, Ordering::SeqCst);
        }
        fn ensure_illuminated(&mut self) {
            self.0.illuminated.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for LoggedSource {
        fn drop(&mut self) {
            self.0.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A dispatcher whose engine answers `outcome` with `similarity` behind
    /// it, whose captures are logged, and whose backoff persists to `path`.
    struct TestRig {
        disp: Disp,
        calls: Arc<RunnerCalls>,
        captures: Arc<CaptureLog>,
        clock: MockClock,
    }

    fn rig_with(
        outcome: VerifyOutcome,
        similarity: Option<f32>,
        backoff: BackoffStore,
        backoff_path: Option<PathBuf>,
    ) -> TestRig {
        let clock = MockClock::new(Instant::now());
        let captures = Arc::new(CaptureLog::default());
        let log = Arc::clone(&captures);
        let daemon = Daemon::new(
            MockSupervisor::new(),
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(Box::new(move || {
                log.opened.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(LoggedSource(Arc::clone(&log))) as Box<dyn CaptureSource>)
            })),
        )
        .unwrap();
        let mut runner = verifier(outcome);
        runner.similarity = similarity;
        let calls = Arc::clone(&runner.calls);
        let disp = DaemonDispatcher::new(daemon, runner, backoff, backoff_path, clock.clone());
        TestRig {
            disp,
            calls,
            captures,
            clock,
        }
    }

    fn rig(outcome: VerifyOutcome, similarity: Option<f32>) -> TestRig {
        rig_with(
            outcome,
            similarity,
            BackoffStore::new(BackoffConfig::default()),
            None,
        )
    }

    /// A dispatcher with the given capture factory, or none.
    fn disp_with_factory(factory: Option<CaptureFactory>) -> (Disp, Arc<RunnerCalls>) {
        let clock = MockClock::new(Instant::now());
        let daemon = Daemon::new(
            MockSupervisor::new(),
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            factory,
        )
        .unwrap();
        let runner = verifier(VerifyOutcome::match_(0.9));
        let calls = Arc::clone(&runner.calls);
        let disp = DaemonDispatcher::new(
            daemon,
            runner,
            BackoffStore::new(BackoffConfig::default()),
            None,
            clock,
        );
        (disp, calls)
    }

    fn phase_and_open(disp: &Disp) -> (LcPhase, bool) {
        let st = disp.state.lock().expect("dispatcher mutex");
        (st.daemon.phase(), st.daemon.capture_open())
    }

    /// The happy path, and everything a test tells: these four fields and no
    /// fifth (the pattern below stops compiling when one is added).
    #[test]
    fn a_test_reports_a_match_and_how_similar_it_was() {
        let rig = rig(VerifyOutcome::match_(0.71), Some(0.71));

        let outcome = rig.disp.test_recognition(1000).expect("a verdict");

        let RecognitionOutcome {
            verdict,
            similarity_percent,
            accept_from_percent,
            liveness,
        } = outcome;
        assert_eq!(verdict, TestVerdict::Match);
        assert_eq!(similarity_percent, 71);
        assert_eq!(accept_from_percent, 36);
        assert_eq!(liveness, TestLiveness::Passed);
    }

    #[test]
    fn a_test_reports_a_face_that_is_not_similar_enough() {
        let rig = rig(VerifyOutcome::no_match("below threshold"), Some(0.22));

        let outcome = rig.disp.test_recognition(1000).expect("a verdict");

        assert_eq!(outcome.verdict, TestVerdict::NoMatch);
        assert_eq!(outcome.similarity_percent, 22);
        assert_eq!(outcome.accept_from_percent, 36);
        assert_eq!(outcome.liveness, TestLiveness::Passed);
    }

    /// The engine knows which gate fired and by how much. The test's caller
    /// is told that the liveness check failed.
    #[test]
    fn a_test_reports_a_failed_liveness_check_without_its_detail() {
        let rig = rig(VerifyOutcome::no_match("pad veto: energy (0.123)"), None);

        let outcome = rig.disp.test_recognition(1000).expect("a verdict");

        assert_eq!(outcome.verdict, TestVerdict::NoMatch);
        assert_eq!(outcome.liveness, TestLiveness::Failed);
        assert_eq!(outcome.similarity_percent, 0, "no comparison is reported");
    }

    #[test]
    fn a_test_reports_no_face_and_no_profile_as_what_they_are() {
        let no_face = rig(VerifyOutcome::no_match("no face"), None);
        let outcome = no_face.disp.test_recognition(1000).expect("a verdict");
        assert_eq!(outcome.verdict, TestVerdict::NoFace);
        assert_eq!(outcome.liveness, TestLiveness::NotChecked);

        let no_profile = rig(VerifyOutcome::no_match("no enrollment"), None);
        let outcome = no_profile.disp.test_recognition(1000).expect("a verdict");
        assert_eq!(outcome.verdict, TestVerdict::NoProfile);
        assert_eq!(outcome.liveness, TestLiveness::NotChecked);
    }

    /// Issue #74. A test that could not be completed left `verdict="failed"`
    /// in the journal and nothing more at the level the daemon runs at, so a
    /// store that would not read and a camera that delivered nothing looked
    /// the same. The engine's reason is logged with it, as a warning. It
    /// names a fault, never a face or a score.
    #[test]
    fn a_test_that_could_not_be_completed_warns_with_the_engines_reason() {
        let rig = rig(VerifyOutcome::unavailable("store error"), None);
        let mut result = None;

        let events = crate::log_capture::logged(|| result = Some(rig.disp.test_recognition(1000)));

        assert!(
            matches!(result, Some(Err(RecognitionTestError::Failed))),
            "the caller is told no more than before"
        );
        let warned: Vec<_> = events
            .iter()
            .filter(|e| e.level == tracing::Level::WARN)
            .collect();
        assert_eq!(warned.len(), 1, "{events:?}");
        assert!(
            warned[0].fields.contains("reason=store error"),
            "{:?}",
            warned[0]
        );
        assert!(
            warned[0].fields.contains("target_uid=1000"),
            "{:?}",
            warned[0]
        );
    }

    /// A verdict, a refusal included, is not a fault: a test that reached
    /// one warns about nothing.
    #[test]
    fn a_test_that_reached_a_verdict_warns_about_nothing() {
        for (outcome, similarity) in [
            (VerifyOutcome::match_(0.71), Some(0.71)),
            (VerifyOutcome::no_match("below threshold"), Some(0.22)),
            (VerifyOutcome::no_match("pad veto: learned"), None),
            (VerifyOutcome::no_match("no face"), None),
            (VerifyOutcome::no_match("no enrollment"), None),
        ] {
            let said = format!("{outcome:?}");
            let rig = rig(outcome, similarity);

            let events = crate::log_capture::logged(|| {
                let _ = rig.disp.test_recognition(1000);
            });

            assert!(
                events.iter().all(|e| e.level != tracing::Level::WARN),
                "{said}: {events:?}"
            );
        }
    }

    /// A test has to predict a login, so it goes through the engine a login
    /// goes through: the dispatcher's one runner serves both.
    #[test]
    fn a_test_uses_the_engine_authentication_uses() {
        let rig = rig(VerifyOutcome::match_(0.71), Some(0.71));

        attempt_fresh(&rig.disp, 1000);
        rig.disp.test_recognition(1000).expect("a verdict");

        assert_eq!(rig.calls.plain.load(Ordering::SeqCst), 1, "the PAM verify");
        assert_eq!(rig.calls.detailed.load(Ordering::SeqCst), 1, "the test");
    }

    /// And it sets the camera up as an authentication does: one capture from
    /// the daemon's own factory, asked for an illuminated window.
    #[test]
    fn a_test_opens_the_capture_the_way_an_authentication_does() {
        let rig = rig(VerifyOutcome::match_(0.71), Some(0.71));

        rig.disp.test_recognition(1000).expect("a verdict");

        assert_eq!(CaptureLog::count(&rig.captures.opened), 1);
        assert_eq!(
            CaptureLog::count(&rig.captures.illuminated),
            1,
            "verification must not start in the dark half of the emitter cycle"
        );
    }

    /// One attempt, with the deadline an authentication gets.
    #[test]
    fn a_test_is_one_attempt_bounded_like_an_authentication() {
        let rig = rig(VerifyOutcome::no_match("no face"), None);

        let before = Instant::now();
        rig.disp.test_recognition(1000).expect("a verdict");
        let after = Instant::now();

        assert_eq!(rig.calls.detailed.load(Ordering::SeqCst), 1, "one attempt");
        let deadline = rig
            .calls
            .detailed_deadline
            .lock()
            .expect("calls")
            .expect("the engine was given a deadline");
        assert!(
            deadline >= before + VERIFY_TIMEOUT && deadline <= after + VERIFY_TIMEOUT,
            "the deadline is the PAM verify timeout from the moment the engine starts"
        );
    }

    /// Whatever the engine concluded, the capture is stopped and let go, and
    /// the lifecycle is cold again: nothing keeps the emitter armed.
    #[test]
    fn the_capture_is_closed_after_a_test_whatever_it_found() {
        for (outcome, similarity) in [
            (VerifyOutcome::match_(0.71), Some(0.71)),
            (VerifyOutcome::no_match("below threshold"), Some(0.22)),
            (VerifyOutcome::no_match("pad veto: learned"), None),
            (VerifyOutcome::no_match("no face"), None),
            (VerifyOutcome::no_match("no enrollment"), None),
            (VerifyOutcome::no_match("timeout"), None),
            (VerifyOutcome::unavailable("inference failed"), None),
        ] {
            let said = format!("{outcome:?}");
            let rig = rig(outcome, similarity);

            let _ = rig.disp.test_recognition(1000);

            assert_eq!(CaptureLog::count(&rig.captures.opened), 1, "{said}");
            assert_eq!(CaptureLog::count(&rig.captures.stopped), 1, "{said}");
            assert_eq!(CaptureLog::count(&rig.captures.dropped), 1, "{said}");
            assert_eq!(phase_and_open(&rig.disp), (LcPhase::Cold, false), "{said}");
        }
    }

    /// Unwinding out of the engine is not an exception to that. (The release
    /// build aborts instead; this is the test build's path.)
    #[test]
    fn the_capture_is_closed_even_if_the_engine_unwinds() {
        struct Unwinding;
        impl VerifyRunner for Unwinding {
            fn run_verify(
                &mut self,
                _capture: &mut dyn CaptureSource,
                _target_uid: u32,
                _deadline: Instant,
            ) -> VerifyOutcome {
                VerifyOutcome::unavailable("unused")
            }
            fn run_verify_detailed(
                &mut self,
                _capture: &mut dyn CaptureSource,
                _target_uid: u32,
                _deadline: Instant,
            ) -> VerifyDetail {
                panic!("the engine fell over")
            }
        }

        let clock = MockClock::new(Instant::now());
        let captures = Arc::new(CaptureLog::default());
        let log = Arc::clone(&captures);
        let daemon = Daemon::new(
            MockSupervisor::new(),
            &models(),
            Duration::from_secs(30),
            clock.clone(),
            Some(Box::new(move || {
                Ok(Box::new(LoggedSource(Arc::clone(&log))) as Box<dyn CaptureSource>)
            })),
        )
        .unwrap();
        let disp = DaemonDispatcher::new(
            daemon,
            Unwinding,
            BackoffStore::new(BackoffConfig::default()),
            None,
            clock,
        );

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = disp.test_recognition(1000);
        }));

        assert!(unwound.is_err(), "the engine's panic propagates");
        assert_eq!(CaptureLog::count(&captures.stopped), 1);
        assert_eq!(CaptureLog::count(&captures.dropped), 1);
    }

    /// An authentication that has the camera keeps it. The test is told the
    /// camera is busy, at once, and has touched nothing.
    #[test]
    fn a_test_during_an_authentication_is_busy_and_leaves_it_alone() {
        let rig = rig(VerifyOutcome::match_(0.71), Some(0.71));
        rig.disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();

        let refused = rig.disp.test_recognition(1000);

        assert_eq!(refused, Err(RecognitionTestError::CameraBusy));
        assert_eq!(rig.calls.detailed.load(Ordering::SeqCst), 0);
        assert_eq!(
            CaptureLog::count(&rig.captures.opened),
            1,
            "no second capture"
        );
        assert_eq!(
            CaptureLog::count(&rig.captures.stopped),
            0,
            "the authentication's capture is still running"
        );
        assert_eq!(phase_and_open(&rig.disp), (LcPhase::Warming, true));

        // And the authentication carries on as if nothing had happened.
        let reply = rig.disp.dispatch(&body(1000, AuthPhase::Verify)).unwrap();
        assert_eq!(reply.verdict, Verdict::Match);
        rig.disp.dispatch(&body(1000, AuthPhase::Release)).unwrap();
    }

    /// `dispatch` holds the dispatcher's lock for the whole of a verify. A
    /// test must not queue behind it: busy is an answer, waiting is not.
    #[test]
    fn a_test_does_not_wait_for_a_verify_in_flight() {
        let rig = rig(VerifyOutcome::match_(0.71), Some(0.71));
        let held = rig.disp.state.lock().expect("lock");

        let start = Instant::now();
        let refused = std::thread::scope(|s| {
            s.spawn(|| rig.disp.test_recognition(1000))
                .join()
                .expect("the test returns")
        });

        drop(held);
        assert_eq!(refused, Err(RecognitionTestError::CameraBusy));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "answered at once, not after the verify"
        );
        assert_eq!(rig.calls.detailed.load(Ordering::SeqCst), 0);
    }

    /// Another program holding the camera is the same condition.
    #[test]
    fn a_camera_another_program_holds_is_busy() {
        let (disp, calls) = disp_with_factory(Some(Box::new(|| {
            Err(DaemonError::CameraBusy(
                "in use by another program (V4L2 VIDIOC_S_FMT returned EBUSY)".into(),
            ))
        })));

        assert_eq!(
            disp.test_recognition(1000),
            Err(RecognitionTestError::CameraBusy)
        );
        assert_eq!(calls.detailed.load(Ordering::SeqCst), 0);
        assert_eq!(phase_and_open(&disp), (LcPhase::Cold, false));
    }

    #[test]
    fn a_test_without_a_camera_says_so() {
        let (none, _) = disp_with_factory(None);
        assert_eq!(
            none.test_recognition(1000),
            Err(RecognitionTestError::NoCamera)
        );
        assert_eq!(phase_and_open(&none), (LcPhase::Cold, false));

        let (unplugged, _) = disp_with_factory(Some(Box::new(|| {
            Err(DaemonError::Capture(
                "no IR camera found via topology selection".into(),
            ))
        })));
        assert_eq!(
            unplugged.test_recognition(1000),
            Err(RecognitionTestError::NoCamera)
        );
        assert_eq!(phase_and_open(&unplugged), (LcPhase::Cold, false));
    }

    /// A test is not an authentication: failing it any number of times
    /// neither counts towards the lockout nor writes the backoff file.
    #[test]
    fn a_failed_test_does_not_count_towards_the_lockout() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("backoff.json");
        let rig = rig_with(
            VerifyOutcome::no_match("below threshold"),
            Some(0.22),
            BackoffStore::new(BackoffConfig::default()),
            Some(path.clone()),
        );

        for _ in 0..8 {
            let outcome = rig.disp.test_recognition(1000).expect("a verdict");
            assert_eq!(outcome.verdict, TestVerdict::NoMatch);
        }

        {
            let st = rig.disp.state.lock().expect("dispatcher mutex");
            assert_eq!(st.backoff.attempts(1000), 0, "no failure was recorded");
            assert!(!st.backoff.is_locked(1000, st.clock.now()));
        }
        assert!(!path.exists(), "the backoff file was never written");

        // The next real attempt is judged as the first one.
        let reply = attempt_fresh(&rig.disp, 1000);
        assert_eq!(reply.verdict, Verdict::NoMatch, "not RateLimited");
    }

    /// Nor does a test consult the lockout or clear it: a locked-out user
    /// can still run one, and passing it does not let them back in.
    #[test]
    fn a_test_neither_reads_nor_clears_a_lockout() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("backoff.json");
        let clock_seed = MockClock::new(Instant::now());
        let mut locked = BackoffStore::new(BackoffConfig::default());
        for _ in 0..3 {
            locked.record_failure(1000, clock_seed.now());
        }
        let rig = rig_with(
            VerifyOutcome::match_(0.71),
            Some(0.71),
            locked,
            Some(path.clone()),
        );
        let remaining_before = backoff_remaining(&rig.disp, 1000);
        assert!(remaining_before > 0, "precondition: uid 1000 is locked out");

        let outcome = rig.disp.test_recognition(1000).expect("a verdict");

        assert_eq!(
            outcome.verdict,
            TestVerdict::Match,
            "the lockout was not read"
        );
        {
            let st = rig.disp.state.lock().expect("dispatcher mutex");
            assert_eq!(st.backoff.attempts(1000), 3, "the lockout was not cleared");
        }
        assert_eq!(backoff_remaining(&rig.disp, 1000), remaining_before);
        assert!(!path.exists(), "the backoff file was never written");

        // A real attempt is still refused.
        let reply = attempt_fresh(&rig.disp, 1000);
        assert_eq!(reply.verdict, Verdict::RateLimited);
        let _ = &rig.clock;
    }

    /// The other direction: the similarity exists for the test alone. A PAM
    /// verify takes the plain path, and its reply for a non-match carries a
    /// score of zero, as it always has.
    #[test]
    fn a_pam_verify_never_carries_what_the_test_is_told() {
        let rig = rig(VerifyOutcome::no_match("below threshold"), Some(0.22));

        let reply = attempt_fresh(&rig.disp, 1000);

        assert_eq!(reply.verdict, Verdict::NoMatch);
        assert_eq!(reply.score, 0.0);
        assert_eq!(reply.reason.as_deref(), Some("score too low"));
        assert_eq!(rig.calls.plain.load(Ordering::SeqCst), 1);
        assert_eq!(
            rig.calls.detailed.load(Ordering::SeqCst),
            0,
            "the detailed path is the test's alone"
        );
    }

    // --- warm timeout (issue #64) ---------------------------------------------

    /// Spec §5.5.2: a stream that was prepared and not verified within the
    /// warm timeout is closed. `Daemon::tick` did that and nothing called
    /// it; the dispatcher's tick is what the listener calls.
    #[test]
    fn a_tick_gives_up_a_warm_capture_after_the_warm_timeout() {
        let rig = rig(VerifyOutcome::match_(0.9), None);
        rig.disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();

        rig.clock.advance(Duration::from_secs(29));
        rig.disp.tick();
        assert_eq!(
            phase_and_open(&rig.disp),
            (LcPhase::Warming, true),
            "inside the warm window the stream is the client's"
        );
        assert_eq!(CaptureLog::count(&rig.captures.stopped), 0);

        rig.clock.advance(Duration::from_secs(2));
        rig.disp.tick();
        assert_eq!(phase_and_open(&rig.disp), (LcPhase::Cold, false));
        assert_eq!(CaptureLog::count(&rig.captures.stopped), 1);
        assert_eq!(
            CaptureLog::count(&rig.captures.dropped),
            1,
            "the camera is given up, not only stopped"
        );
    }

    /// The client that comes back after that is told the truth: there is no
    /// stream to verify on. That is not a failed attempt.
    #[test]
    fn a_verify_after_the_warm_timeout_is_refused_and_counts_for_nothing() {
        let rig = rig(VerifyOutcome::match_(0.9), None);
        rig.disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();
        rig.clock.advance(Duration::from_secs(31));
        rig.disp.tick();

        let late = rig.disp.dispatch(&body(1000, AuthPhase::Verify));

        assert!(late.is_err(), "{late:?}");
        assert_eq!(rig.calls.plain.load(Ordering::SeqCst), 0);
        let st = rig.disp.state.lock().expect("dispatcher mutex");
        assert_eq!(st.backoff.attempts(1000), 0);
    }

    /// The warm timeout is about a stream nobody verifies on. One that is
    /// being verified on is not its business; the listener's bounds on the
    /// connection end that one.
    #[test]
    fn a_tick_leaves_a_stream_that_was_verified_on_alone() {
        let rig = rig(VerifyOutcome::no_match("below threshold"), Some(0.2));
        rig.disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();
        rig.disp.dispatch(&body(1000, AuthPhase::Verify)).unwrap();

        rig.clock.advance(Duration::from_secs(120));
        rig.disp.tick();

        assert_eq!(phase_and_open(&rig.disp), (LcPhase::Verifying, true));
        assert_eq!(CaptureLog::count(&rig.captures.stopped), 0);
    }

    /// The listener ticks from the thread that serves the socket. A verify
    /// or a recognition test holds the dispatcher for seconds, and neither
    /// is a warm stream: the tick skips, it does not queue.
    #[test]
    fn a_tick_does_not_wait_for_whoever_holds_the_dispatcher() {
        let rig = rig(VerifyOutcome::match_(0.9), None);
        rig.disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();
        rig.clock.advance(Duration::from_secs(31));
        let held = rig.disp.state.lock().expect("lock");

        let (tx, rx) = std::sync::mpsc::channel();
        let returned = std::thread::scope(|s| {
            s.spawn(|| {
                rig.disp.tick();
                let _ = tx.send(());
            });
            let returned = rx.recv_timeout(Duration::from_secs(1)).is_ok();
            assert_eq!(held.daemon.phase(), LcPhase::Warming, "nothing was done");
            // Let go before the scope joins, so that a tick that did wait
            // fails this test instead of hanging it.
            drop(held);
            returned
        });
        assert!(returned, "the tick waited for the dispatcher");

        // The next tick finds the lock free and does what this one could not.
        rig.disp.tick();
        assert_eq!(phase_and_open(&rig.disp), (LcPhase::Cold, false));
    }

    fn socket_send(stream: &std::os::unix::net::UnixStream, msg: &impl serde::Serialize) {
        let mut writer = stream.try_clone().expect("clone");
        namtor_proto::framing::encode(msg, &mut writer).expect("encode");
    }

    fn socket_recv<T: serde::de::DeserializeOwned>(stream: &std::os::unix::net::UnixStream) -> T {
        let mut reader = stream.try_clone().expect("clone");
        let value = namtor_proto::framing::decode(&mut reader).expect("decode");
        serde_json::from_value(value).expect("the expected message")
    }

    fn socket_status(stream: &std::os::unix::net::UnixStream) -> StatusReply {
        socket_send(stream, &namtor_proto::pam::AuthRequest::Status);
        socket_recv(stream)
    }

    /// As the daemon is wired: the PAM listener over the dispatcher. A
    /// client prepares, keeps its connection and keeps talking, so nothing
    /// about the connection ends it. Thirty seconds on (the clock is the
    /// test's) the camera is closed all the same, on the listener's
    /// schedule.
    #[test]
    fn the_listener_gives_up_a_warm_stream_whatever_its_client_does() {
        use crate::listener::{ConnectionLimits, Listener};
        use namtor_proto::pam::{AuthRequest, HelloMsg, StreamState};

        let TestRig {
            disp,
            captures,
            clock,
            ..
        } = rig(VerifyOutcome::match_(0.9), None);
        let disp = Arc::new(disp);
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, gid, disp.clone())
            .expect("bind")
            // The connection's own bounds are out of the way.
            .with_limits(ConnectionLimits {
                idle: Duration::from_secs(60),
                total: Duration::from_secs(60),
            });
        let served = std::thread::spawn(move || listener.accept_one_blocking());

        let s = std::os::unix::net::UnixStream::connect(&sock).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let hello: HelloMsg = socket_recv(&s);
        let mut prepare = body(1000, AuthPhase::Prepare);
        prepare.nonce = hello.nonce;
        socket_send(&s, &AuthRequest::Auth(prepare.clone()));
        let _: AuthReply = socket_recv(&s);
        assert_eq!(socket_status(&s).stream, StreamState::Warming);
        assert_eq!(CaptureLog::count(&captures.stopped), 0);

        clock.advance(Duration::from_secs(31));

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut stream = socket_status(&s).stream;
        while stream != StreamState::Closed && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            stream = socket_status(&s).stream;
        }
        assert_eq!(
            stream,
            StreamState::Closed,
            "the warm timeout has to fire while the connection is open"
        );
        assert_eq!(CaptureLog::count(&captures.stopped), 1);
        assert_eq!(CaptureLog::count(&captures.dropped), 1);

        // The client is still served, and is told that its stream is gone.
        let mut verify = prepare;
        verify.phase = AuthPhase::Verify;
        socket_send(&s, &AuthRequest::Auth(verify));
        let reply: AuthReply = socket_recv(&s);
        assert_eq!(reply.verdict, Verdict::Unavailable);

        drop(s);
        served.join().expect("join").expect("served");
        assert_eq!(phase_and_open(&disp), (LcPhase::Cold, false));
    }

    /// And with nobody connected at all: the accept loop is the schedule,
    /// not the arrival of a client.
    #[test]
    fn the_accept_loop_gives_up_a_warm_stream_with_no_client_connected() {
        use crate::listener::Listener;

        let TestRig {
            disp,
            captures,
            clock,
            ..
        } = rig(VerifyOutcome::match_(0.9), None);
        let disp = Arc::new(disp);
        let tmp = tempfile::tempdir().expect("tmpdir");
        let listener =
            Listener::bind(&tmp.path().join("auth.sock"), 0u32, disp.clone()).expect("bind");
        disp.dispatch(&body(1000, AuthPhase::Prepare)).unwrap();

        assert!(listener.accept_one().expect("accept_one").is_none());
        assert_eq!(
            phase_and_open(&disp),
            (LcPhase::Warming, true),
            "inside the warm window the accept loop leaves the stream alone"
        );

        clock.advance(Duration::from_secs(31));
        assert!(listener.accept_one().expect("accept_one").is_none());

        assert_eq!(phase_and_open(&disp), (LcPhase::Cold, false));
        assert_eq!(CaptureLog::count(&captures.stopped), 1);
    }

    /// The PAM socket speaks `LifecycleDispatch`: three phases and a status
    /// snapshot. None of them is a test, and the match below stops compiling
    /// if a phase is added without deciding that here.
    #[test]
    fn no_pam_request_runs_a_test() {
        let rig = rig(VerifyOutcome::no_match("below threshold"), Some(0.22));

        for phase in [AuthPhase::Prepare, AuthPhase::Verify, AuthPhase::Release] {
            match phase {
                AuthPhase::Prepare | AuthPhase::Verify | AuthPhase::Release => {}
            }
            let reply = rig.disp.dispatch(&body(1000, phase)).unwrap();
            assert_eq!(reply.score, 0.0, "{phase:?}");
        }
        let _ = rig.disp.snapshot();

        assert_eq!(rig.calls.detailed.load(Ordering::SeqCst), 0);
    }
}
