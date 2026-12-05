// SPDX-License-Identifier: GPL-3.0-only
//! Emitter on/off state machine (spec §4.10.2).
//!
//! The emitter is on for as long as a measurement is reading frames, and
//! dark otherwise (issue #46). Reading means asking for a frame: every pull,
//! and every start of a measurement, is recorded as demand (invariant 1
//! below says by whom). An on-window ends when nothing has asked for a frame
//! for longer than the idle limit (`idle_off_ms`, default 2000) — an open
//! capture kept warm after an authentication, a frame pull that never
//! returns, a consumer that stalled.
//! 850 nm emission is invisible: without this bound nobody would notice an
//! emitter left lit by a hung pipeline.
//!
//! There is no limit on how long an on-window lasts while frames are being
//! requested. Until #46 a window was cut after 2 s of on-time and re-opened
//! 300 ms later (the #30 fix). Each cut cost the reference camera a stream
//! blackout of about 390 ms and an auto-exposure restart, and the per-frame
//! strobe its firmware runs while the control is on already is a duty cycle.
//!
//! [`EmitterCycle`] tracks three phases and nothing else:
//!
//! - `On` — illuminated; ends when demand has been absent for more than
//!   `idle_off_ms`, or with a stop.
//! - `Cooldown` — dark after a forced-off. The next frame request turns the
//!   emitter on again once the cooldown (default 300 ms) has passed.
//! - `Off` — dark until an explicit start (never activated, stopped, or a
//!   device such as always-on hardware that is not ours to control).
//!
//! All methods take `now: Instant` from the caller, so the machine is fully
//! deterministic under a mock clock and holds no clock of its own.
//!
//! Two invariants carry the safety:
//!
//! 1. **Only recorded demand keeps an on-window open.**
//!    [`EmitterCycle::note_demand`] is the one way to push the idle deadline
//!    out; turning on while already on ([`EmitterCycle::activate`]) extends
//!    nothing. What counts as demand is the caller's to say, and the capture
//!    one layer up (`live_capture`) records three things: every frame pull,
//!    the start of a capture, and the entry into a verification. The last
//!    two are not frames being read but an announcement that they are about
//!    to be, so a caller that announces and then pulls nothing holds the
//!    emitter for one idle limit, each time it does so. Nothing in this
//!    machine tells an announcement from a pull.
//! 2. **Idleness is re-evaluated every tick.** A force-off write that fails
//!    leaves the phase `On`, so the next tick returns [`CycleAction::Expire`]
//!    again and the caller retries — the watchdog never switches itself off.

use std::time::{Duration, Instant};

/// Default dark gap between a forced-off and the next turn-on, in
/// milliseconds.
pub const DEFAULT_COOLDOWN_MS: u32 = 300;

/// Default idle limit, in milliseconds: the longest the emitter stays on
/// with no frame being requested (spec §4.10.2; quirks may override via
/// `[emitter.lifecycle] idle_off_ms`, within the range
/// `namtor_hwdb::quirks::LifecycleCfg` gives).
pub const DEFAULT_IDLE_OFF_MS: u32 = 2000;

/// Which phase the emitter is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyclePhase {
    /// Dark until an explicit start: never activated, or stopped.
    Off,
    /// Illuminated, for as long as frames keep being requested.
    On,
    /// Dark after a forced-off; waiting out the cooldown before a frame
    /// request may turn the emitter on again.
    Cooldown,
}

/// What [`EmitterCycle::tick`] asks the caller to do. The caller performs the
/// device write and reports the outcome back through
/// [`EmitterCycle::activate`] or [`EmitterCycle::force_off`]; the machine
/// never touches the device itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleAction {
    /// Nothing to do.
    None,
    /// Nothing has asked for a frame for longer than the idle limit. The
    /// caller must force the emitter off; on success it records the
    /// transition with [`EmitterCycle::force_off`]. On failure the phase
    /// stays `On`, so the next tick returns `Expire` again and the write is
    /// retried.
    Expire,
    /// The cooldown has elapsed. The caller may turn the emitter on; on
    /// success it records the transition with [`EmitterCycle::activate`]. On
    /// failure the phase stays `Cooldown`, so the next tick returns `Rearm`
    /// again and the write is retried.
    Rearm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CycleState {
    /// Not cycling. `since` records when the emitter went dark by our own
    /// action (stop/darken), so a verify/start transition can wait out the
    /// full cooldown before turning on again instead of skipping it.
    /// `None` means the emitter was never controlled on (no wait owed).
    Off {
        since: Option<Instant>,
    },
    /// `since` is the turn-on; `demand` is the latest frame request, which
    /// the idle limit counts from.
    On {
        since: Instant,
        demand: Instant,
    },
    Cooldown {
        since: Instant,
    },
}

/// The emitter on/off state machine. Pure: all time comes in as parameters.
#[derive(Debug, Clone, Copy)]
pub struct EmitterCycle {
    idle_off_ms: u32,
    cooldown_ms: u32,
    state: CycleState,
}

impl EmitterCycle {
    pub fn new(idle_off_ms: u32, cooldown_ms: u32) -> Self {
        Self {
            idle_off_ms,
            cooldown_ms,
            state: CycleState::Off { since: None },
        }
    }

    /// Configured idle limit, for transition diagnostics.
    pub fn idle_off_ms(&self) -> u32 {
        self.idle_off_ms
    }

    /// Configured cooldown, for transition diagnostics.
    pub fn cooldown_ms(&self) -> u32 {
        self.cooldown_ms
    }

    fn idle_off(&self) -> Duration {
        Duration::from_millis(u64::from(self.idle_off_ms))
    }

    fn cooldown(&self) -> Duration {
        Duration::from_millis(u64::from(self.cooldown_ms))
    }

    pub fn phase(&self) -> CyclePhase {
        match self.state {
            CycleState::Off { .. } => CyclePhase::Off,
            CycleState::On { .. } => CyclePhase::On,
            CycleState::Cooldown { .. } => CyclePhase::Cooldown,
        }
    }

    /// How long a turn-on must still wait to honour the full cooldown, given
    /// how long the emitter has already been dark. `ZERO` means a turn-on is
    /// allowed now. Only meaningful when not `On` (the caller checks that
    /// first); while `On` it returns `ZERO`.
    pub fn rearm_allowed_in(&self, now: Instant) -> Duration {
        let dark_since = match self.state {
            CycleState::On { .. } => return Duration::ZERO,
            CycleState::Cooldown { since } => since,
            CycleState::Off { since } => match since {
                Some(s) => s,
                // Never controlled on: no dark gap is owed.
                None => return Duration::ZERO,
            },
        };
        let dark_for = now.saturating_duration_since(dark_since);
        self.cooldown().saturating_sub(dark_for)
    }

    /// Time the emitter has been on in the current window, if it is on.
    pub fn on_elapsed(&self, now: Instant) -> Option<Duration> {
        match self.state {
            CycleState::On { since, .. } => Some(now.saturating_duration_since(since)),
            _ => None,
        }
    }

    /// Time since a frame was last requested, if the emitter is on.
    pub fn idle_elapsed(&self, now: Instant) -> Option<Duration> {
        match self.state {
            CycleState::On { demand, .. } => Some(now.saturating_duration_since(demand)),
            _ => None,
        }
    }

    /// How much longer the emitter may stay on if nothing asks for a frame,
    /// if it is on. `ZERO` once the idle limit has been reached.
    pub fn idle_left(&self, now: Instant) -> Option<Duration> {
        self.idle_elapsed(now)
            .map(|idle| self.idle_off().saturating_sub(idle))
    }

    /// Record a successful turn-on. The turn-on counts as the window's first
    /// frame request: whoever lit the emitter is about to read.
    ///
    /// A no-op while already `On`: turning on again is not demand.
    pub fn activate(&mut self, now: Instant) {
        if matches!(self.state, CycleState::On { .. }) {
            return;
        }
        self.state = CycleState::On {
            since: now,
            demand: now,
        };
    }

    /// Record that a frame is being requested. While `On` this is what keeps
    /// the emitter lit; in any other phase there is no window to keep open
    /// and it does nothing.
    pub fn note_demand(&mut self, now: Instant) {
        if let CycleState::On { since, .. } = self.state {
            self.state = CycleState::On { since, demand: now };
        }
    }

    /// Record a successful force-off: `On` → `Cooldown`. A no-op when not
    /// `On` — repeated force-offs (e.g. retried writes) never extend or
    /// restart the cooldown.
    pub fn force_off(&mut self, now: Instant) {
        if matches!(self.state, CycleState::On { .. }) {
            self.state = CycleState::Cooldown { since: now };
        }
    }

    /// Record that the emitter is fully off and must stay off until an
    /// explicit re-arm: stop/drop. `now` stamps when the emitter went dark,
    /// so a later verify/start transition can wait out any remaining cooldown
    /// instead of turning on sooner than `cooldown_ms` after the darkening.
    pub fn deactivate(&mut self, now: Instant) {
        self.state = CycleState::Off { since: Some(now) };
    }

    /// Enter the cooldown phase without a device write. Used when a turn-on
    /// attempt failed at a point where retries should pace themselves by the
    /// cooldown rather than hammering the device per frame.
    pub fn enter_cooldown(&mut self, now: Instant) {
        self.state = CycleState::Cooldown { since: now };
    }

    /// Evaluate the machine at `now`.
    pub fn tick(&mut self, now: Instant) -> CycleAction {
        match self.state {
            CycleState::Off { .. } => CycleAction::None,
            // Strictly after: exactly idle_off_ms without a request is still
            // legal.
            CycleState::On { demand, .. } => {
                if now.saturating_duration_since(demand) > self.idle_off() {
                    CycleAction::Expire
                } else {
                    CycleAction::None
                }
            }
            // Inclusive: a cooldown of exactly cooldown_ms has elapsed.
            CycleState::Cooldown { since } => {
                if now.saturating_duration_since(since) >= self.cooldown() {
                    CycleAction::Rearm
                } else {
                    CycleAction::None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed epoch so every Instant in this module is deterministic.
    fn epoch() -> Instant {
        // A real Instant (monotonic base) is required; relative arithmetic
        // below keeps everything deterministic regardless of the base.
        Instant::now()
    }

    fn ms(m: u64) -> Duration {
        Duration::from_millis(m)
    }

    fn cycler(idle_off_ms: u64, cooldown_ms: u64) -> EmitterCycle {
        EmitterCycle::new(idle_off_ms as u32, cooldown_ms as u32)
    }

    /// With nobody asking for frames the window ends strictly after the idle
    /// limit. The turn-on itself counts as the first request.
    #[test]
    fn an_on_window_expires_strictly_after_the_idle_limit() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        assert_eq!(c.phase(), CyclePhase::On);

        assert_eq!(c.tick(t0 + ms(1999)), CycleAction::None, "1999 < 2000");
        assert_eq!(
            c.tick(t0 + ms(2000)),
            CycleAction::None,
            "expiry is strictly after the idle limit, not at it"
        );
        assert_eq!(c.tick(t0 + ms(2001)), CycleAction::Expire);
    }

    /// Issue #46: a frame request pushes the idle deadline out, so the limit
    /// counts from the last request and not from the turn-on.
    #[test]
    fn a_frame_request_pushes_the_idle_deadline_out() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);

        c.note_demand(t0 + ms(1500));
        assert_eq!(
            c.tick(t0 + ms(2001)),
            CycleAction::None,
            "2001 ms after the turn-on, but 501 ms after the last request"
        );
        assert_eq!(c.tick(t0 + ms(3500)), CycleAction::None, "2000 ms idle");
        assert_eq!(c.tick(t0 + ms(3501)), CycleAction::Expire, "2001 ms idle");
    }

    /// Issue #46: a session stays on for as long as frames are requested,
    /// however long that is, and ends once they stop. Frame requests every
    /// 33 ms (30 fps) for ten minutes.
    #[test]
    fn a_session_stays_on_for_as_long_as_frames_are_requested() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);

        let mut last_request = t0;
        for step in 1..=18_182 {
            let t = t0 + ms(33 * step);
            c.note_demand(t);
            assert_eq!(
                c.tick(t),
                CycleAction::None,
                "the window must not end {} ms in, with frames still requested",
                33 * step
            );
            last_request = t;
        }

        assert_eq!(c.on_elapsed(last_request), Some(ms(33 * 18_182)));
        assert_eq!(c.tick(last_request + ms(2000)), CycleAction::None);
        assert_eq!(
            c.tick(last_request + ms(2001)),
            CycleAction::Expire,
            "once the requests stop, the idle limit ends the window"
        );
    }

    /// A request for a frame cannot turn the emitter on by itself, and it
    /// must not disturb a cooldown that is running.
    #[test]
    fn a_frame_request_outside_an_on_window_changes_nothing() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.note_demand(t0);
        assert_eq!(c.phase(), CyclePhase::Off, "never activated");

        c.activate(t0);
        c.force_off(t0 + ms(100));
        c.note_demand(t0 + ms(350));
        assert_eq!(c.phase(), CyclePhase::Cooldown);
        assert_eq!(
            c.tick(t0 + ms(399)),
            CycleAction::None,
            "the cooldown is still anchored at the force-off"
        );
        assert_eq!(c.tick(t0 + ms(400)), CycleAction::Rearm);
    }

    #[test]
    fn idle_left_counts_down_from_the_last_request() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        assert_eq!(c.idle_left(t0), None, "not on");
        c.activate(t0);
        assert_eq!(c.idle_left(t0 + ms(500)), Some(ms(1500)));

        c.note_demand(t0 + ms(1900));
        assert_eq!(c.idle_elapsed(t0 + ms(2000)), Some(ms(100)));
        assert_eq!(c.idle_left(t0 + ms(2000)), Some(ms(1900)));
        assert_eq!(
            c.idle_left(t0 + ms(9000)),
            Some(Duration::ZERO),
            "never negative"
        );

        c.force_off(t0 + ms(9000));
        assert_eq!(c.idle_left(t0 + ms(9001)), None);
    }

    #[test]
    fn cooldown_elapses_before_rearm() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.force_off(t0 + ms(2000));
        assert_eq!(c.phase(), CyclePhase::Cooldown);

        assert_eq!(c.tick(t0 + ms(2299)), CycleAction::None, "299 < 300");
        assert_eq!(c.tick(t0 + ms(2300)), CycleAction::Rearm, "300 >= 300");
    }

    /// Turning on while already on is not demand: only
    /// [`EmitterCycle::note_demand`] keeps a window open. Which calls record
    /// demand is the capture's decision, one layer up; this machine only
    /// makes sure that a turn-on is not one by accident.
    #[test]
    fn activating_while_on_is_not_demand() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.activate(t0 + ms(1500));
        c.activate(t0 + ms(1990));

        assert_eq!(
            c.tick(t0 + ms(2001)),
            CycleAction::Expire,
            "the idle limit still counts from t0 despite the re-activate calls"
        );
    }

    #[test]
    fn on_elapsed_reports_live_on_time() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        assert_eq!(c.on_elapsed(t0), None, "not on yet");
        c.activate(t0);
        assert_eq!(c.on_elapsed(t0 + ms(500)), Some(ms(500)));
        c.force_off(t0 + ms(600));
        assert_eq!(c.on_elapsed(t0 + ms(700)), None);
    }

    /// The verify/start transition path waits out the full cooldown: the
    /// wait owed is the remaining cooldown, and it shrinks with time already
    /// spent dark. It never goes negative, and it is `ZERO` once elapsed.
    #[test]
    fn rearm_allowed_in_waits_out_the_full_cooldown() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.force_off(t0 + ms(2000));

        assert_eq!(
            c.rearm_allowed_in(t0 + ms(2050)),
            ms(250),
            "50 ms into a 300 ms cooldown: 250 ms still owed"
        );
        assert_eq!(c.rearm_allowed_in(t0 + ms(2300)), Duration::ZERO);
        assert_eq!(
            c.rearm_allowed_in(t0 + ms(5000)),
            Duration::ZERO,
            "no wait owed after the cooldown has fully elapsed"
        );
    }

    /// A stop stamps when the emitter went dark, so a verify/start
    /// transition after a short stop honours the cooldown too: turning on
    /// again is a new emission window and must respect the same dark gap.
    #[test]
    fn rearm_allowed_in_after_deactivate_honours_remaining_cooldown() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.deactivate(t0 + ms(1000));

        assert_eq!(
            c.rearm_allowed_in(t0 + ms(1150)),
            ms(150),
            "150 ms dark since the stop: 150 ms still owed"
        );
        assert_eq!(
            c.rearm_allowed_in(t0 + ms(1300)),
            Duration::ZERO,
            "a stop older than the cooldown owes nothing"
        );

        // A never-activated guard (Off with no stamp) owes no wait.
        let c2 = cycler(2000, 300);
        assert_eq!(c2.rearm_allowed_in(t0), Duration::ZERO);
    }

    /// While `On` there is never a wait to report: the caller handles the
    /// on-phase (nothing to turn on) before consulting the wait.
    #[test]
    fn rearm_allowed_in_is_zero_while_on() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        assert_eq!(c.rearm_allowed_in(t0 + ms(100)), Duration::ZERO);
    }

    #[test]
    fn deactivate_then_activate_starts_a_fresh_window_without_cooldown() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.force_off(t0 + ms(1000));
        c.deactivate(t0 + ms(1000));
        assert_eq!(c.phase(), CyclePhase::Off);

        // The fresh window starts at the activate, but the cooldown wait is
        // measured from the deactivate stamp.
        assert_eq!(c.rearm_allowed_in(t0 + ms(1050)), ms(250));
        let t2 = t0 + ms(4000);
        c.activate(t2);
        assert_eq!(c.phase(), CyclePhase::On);
        assert_eq!(c.tick(t2 + ms(1999)), CycleAction::None);
        assert_eq!(c.tick(t2 + ms(2001)), CycleAction::Expire);
    }

    /// Repeated force-offs must not extend or restart the cooldown.
    #[test]
    fn repeated_force_offs_do_not_restart_cooldown() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.activate(t0);
        c.force_off(t0 + ms(2000));
        c.force_off(t0 + ms(2100));
        c.force_off(t0 + ms(2200));

        assert_eq!(
            c.tick(t0 + ms(2300)),
            CycleAction::Rearm,
            "cooldown anchored at the first force-off"
        );
    }

    #[test]
    fn force_off_and_deactivate_when_off_are_noops() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.force_off(t0);
        c.deactivate(t0);
        assert_eq!(c.phase(), CyclePhase::Off);
        assert_eq!(c.tick(t0 + ms(5000)), CycleAction::None);
    }

    /// A turn-on failure enters cooldown so retries pace themselves; the
    /// cooldown then elapses into a Rearm normally.
    #[test]
    fn enter_cooldown_paces_retry_until_rearm() {
        let t0 = epoch();
        let mut c = cycler(2000, 300);
        c.enter_cooldown(t0);
        assert_eq!(c.phase(), CyclePhase::Cooldown);
        assert_eq!(c.tick(t0 + ms(299)), CycleAction::None);
        assert_eq!(c.tick(t0 + ms(300)), CycleAction::Rearm);
    }

    /// 300 ms cooldown, 2000 ms idle limit (spec §4.10.2).
    #[test]
    fn defaults_match_the_spec() {
        assert_eq!(DEFAULT_COOLDOWN_MS, 300);
        assert_eq!(DEFAULT_IDLE_OFF_MS, 2000);
    }
}
