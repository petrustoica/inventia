#![forbid(unsafe_code)]

//! Frame pacing for the Settings "Max Framerate": the event loop asks
//! [`FramePacer::plan`] whether to draw now or wait, so a capped rate is honoured for every
//! frame, drags included (no `ControlFlow::Poll` busy loop). `max_fps == 0` (Unlimited) keeps
//! the uncapped behaviour: poll while dragging, a short 8 ms wait otherwise.

use web_time::{Duration, Instant};

/// Wait used between frames while something keeps asking for frames and the rate is unlimited.
pub const UNLIMITED_WAIT: Duration = Duration::from_millis(8);

/// What the event loop does after `about_to_wait`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Spin the loop (unlimited rate while dragging).
    Poll,
    /// Sleep until this instant (or until an event arrives).
    WaitUntil(Instant),
}

/// Longest sleep when nothing is going on.
const MAX_SLEEP: Duration = Duration::from_secs(5);

/// The pacing decision for one `about_to_wait`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pacing {
    /// Request a redraw now.
    pub redraw_now: bool,
    pub flow: Flow,
}

/// Remembers when the last frame was drawn.
#[derive(Clone, Copy, Debug, Default)]
pub struct FramePacer {
    last_frame: Option<Instant>,
}

/// Shortest time between two frames at `max_fps` (`None` = unlimited).
pub fn frame_interval(max_fps: u32) -> Option<Duration> {
    (max_fps > 0).then(|| Duration::from_secs_f64(1.0 / f64::from(max_fps)))
}

impl FramePacer {
    /// Call when a frame is drawn.
    pub fn frame_drawn(&mut self, at: Instant) {
        self.last_frame = Some(at);
    }

    pub fn last_frame(&self) -> Option<Instant> {
        self.last_frame
    }

    /// `max_fps` is read on every call, so a changed setting applies on the next frame.
    /// `wants_frame`: something needs a frame (input, dirty scene, animation, drag);
    /// `repaint_after`: the frame egui asked for, counted from the last one drawn (a tooltip
    /// that is due, a notice that goes away).
    pub fn plan(&self, max_fps: u32, now: Instant, wants_frame: bool, active_drag: bool, repaint_after: Duration) -> Pacing {
        let due = self.last_frame.unwrap_or(now).checked_add(repaint_after);
        if !wants_frame && due.is_none_or(|t| now < t) {
            let sleep = now + MAX_SLEEP;
            return Pacing { redraw_now: false, flow: Flow::WaitUntil(due.map_or(sleep, |t| t.min(sleep))) };
        }
        let Some(interval) = frame_interval(max_fps) else {
            let flow = if active_drag { Flow::Poll } else { Flow::WaitUntil(now + UNLIMITED_WAIT) };
            return Pacing { redraw_now: true, flow };
        };
        match self.last_frame.map(|t| t + interval) {
            Some(deadline) if now < deadline => Pacing { redraw_now: false, flow: Flow::WaitUntil(deadline) },
            _ => Pacing { redraw_now: true, flow: Flow::WaitUntil(now + interval) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Duration = Duration::from_secs(5);

    /// Simulates a busy loop: every wake-up that is allowed to draw draws at once. Returns the
    /// frame times over `span`.
    fn run(max_fps: u32, drag: bool, span: Duration) -> (Vec<Instant>, bool) {
        let t0 = Instant::now();
        let mut pacer = FramePacer::default();
        let mut now = t0;
        let mut frames = Vec::new();
        let mut polled = false;
        while now < t0 + span {
            let p = pacer.plan(max_fps, now, true, drag, IDLE);
            if p.redraw_now {
                pacer.frame_drawn(now);
                frames.push(now);
            }
            now = match p.flow {
                Flow::Poll => {
                    polled = true;
                    now + Duration::from_micros(100)
                }
                Flow::WaitUntil(t) => t.max(now + Duration::from_micros(100)),
            };
        }
        (frames, polled)
    }

    #[test]
    fn capped_rate_spaces_frames_by_the_interval_during_drags_too() {
        for drag in [false, true] {
            let (frames, polled) = run(60, drag, Duration::from_secs(1));
            assert!(!polled, "drag {drag}: no Poll busy loop at 60 FPS");
            for w in frames.windows(2) {
                assert!(w[1] - w[0] >= Duration::from_secs_f64(1.0 / 60.0), "drag {drag}: {:?}", w[1] - w[0]);
            }
            assert!((59..=61).contains(&frames.len()), "drag {drag}: {} frames in 1 s", frames.len());
        }
    }

    #[test]
    fn a_frame_asked_for_early_waits_for_the_deadline() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::default();
        pacer.frame_drawn(t0);
        let p = pacer.plan(60, t0 + Duration::from_millis(2), true, true, IDLE);
        assert!(!p.redraw_now);
        assert_eq!(p.flow, Flow::WaitUntil(t0 + Duration::from_secs_f64(1.0 / 60.0)));
    }

    #[test]
    fn unlimited_keeps_poll_while_dragging_and_the_short_wait_otherwise() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::default();
        pacer.frame_drawn(t0);
        let now = t0 + Duration::from_micros(10);
        assert_eq!(pacer.plan(0, now, true, true, IDLE), Pacing { redraw_now: true, flow: Flow::Poll });
        assert_eq!(pacer.plan(0, now, true, false, IDLE), Pacing { redraw_now: true, flow: Flow::WaitUntil(now + UNLIMITED_WAIT) });
    }

    #[test]
    fn nothing_to_draw_sleeps_for_the_idle_delay() {
        let now = Instant::now();
        let p = FramePacer::default().plan(60, now, false, false, IDLE);
        assert_eq!(p, Pacing { redraw_now: false, flow: Flow::WaitUntil(now + IDLE) });
    }

    /// Tooltips ask for a frame half a second later: without it they never appear.
    #[test]
    fn a_frame_asked_for_later_is_drawn_when_due() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::default();
        pacer.frame_drawn(t0);
        let later = Duration::from_millis(500);
        let p = pacer.plan(60, t0 + Duration::from_millis(400), false, false, later);
        assert_eq!(p, Pacing { redraw_now: false, flow: Flow::WaitUntil(t0 + later) });
        assert!(pacer.plan(60, t0 + later, false, false, later).redraw_now);
        assert!(!pacer.plan(60, t0 + later, false, false, Duration::MAX).redraw_now, "nothing asked for");
    }

    #[test]
    fn a_changed_setting_applies_on_the_next_plan() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::default();
        pacer.frame_drawn(t0);
        let now = t0 + Duration::from_millis(10);
        assert!(!pacer.plan(60, now, true, false, IDLE).redraw_now, "60 FPS: 10 ms is too early");
        assert!(pacer.plan(144, now, true, false, IDLE).redraw_now, "144 FPS: 10 ms is late enough");
        assert!(pacer.plan(0, now, true, false, IDLE).redraw_now, "Unlimited");
    }
}
