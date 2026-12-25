//! How quick the interface is, for the log: a line per minute in which something was drawn, and
//! one for every very slow frame.

use std::time::Duration;

use web_time::Instant;

const EVERY: Duration = Duration::from_secs(60);
/// Below 20 frames a second it feels slow.
const SLOW_MS: f64 = 50.0;
const VERY_SLOW_MS: f64 = 200.0;

/// One frame: milliseconds in all and by part of the work.
pub struct Frame {
    pub ms: f64,
    pub parts: Vec<(&'static str, f64)>,
    pub triangles: usize,
}

#[derive(Default)]
pub struct FrameLog {
    since: Option<Instant>,
    times: Vec<f32>,
    worst: Option<Frame>,
    told_at: Option<Instant>,
}

fn parts_text(f: &Frame) -> String {
    let mut parts = f.parts.clone();
    parts.sort_by(|a, b| b.1.total_cmp(&a.1));
    parts.iter().take(4).map(|(n, ms)| format!("{n} {ms:.0} ms")).collect::<Vec<_>>().join(", ")
}

impl FrameLog {
    /// Takes in a frame; answers with the lines to log.
    pub fn add(&mut self, now: Instant, f: Frame) -> Vec<String> {
        let mut out = Vec::new();
        // A minute without a frame is not reported, and does not make the next one longer.
        if self.since.is_some_and(|s| now.duration_since(s) >= EVERY) {
            out.extend(self.summary());
            *self = Self { told_at: self.told_at, ..Self::default() };
        }
        self.since.get_or_insert(now);
        self.times.push(f.ms as f32);
        if f.ms >= VERY_SLOW_MS && self.told_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5)) {
            self.told_at = Some(now);
            out.push(format!("Slow frame: {:.0} ms ({}), {} triangles", f.ms, parts_text(&f), f.triangles));
        }
        if self.worst.as_ref().is_none_or(|w| w.ms < f.ms) {
            self.worst = Some(f);
        }
        out
    }

    fn summary(&mut self) -> Option<String> {
        let worst = self.worst.as_ref()?;
        self.times.sort_by(f32::total_cmp);
        let at = |part: f64| self.times[((self.times.len() - 1) as f64 * part) as usize];
        let slow = self.times.iter().filter(|t| f64::from(**t) >= SLOW_MS).count();
        Some(format!(
            "Frames in a minute: {}, half under {:.1} ms, 95 % under {:.1} ms, longest {:.0} ms ({}), {slow} slower than {SLOW_MS:.0} ms, {} triangles",
            self.times.len(),
            at(0.5),
            at(0.95),
            worst.ms,
            parts_text(worst),
            worst.triangles
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_is_one_line_and_a_very_slow_frame_its_own() {
        let t0 = Instant::now();
        let mut log = FrameLog::default();
        let frame = |ms| Frame { ms, parts: vec![("interface", ms * 0.75), ("graphics", ms * 0.25)], triangles: 1200 };
        let mut lines = Vec::new();
        for i in 0..100 {
            lines.extend(log.add(t0 + Duration::from_millis(100 * i), frame(if i == 50 { 400.0 } else { 10.0 })));
        }
        assert_eq!(lines, ["Slow frame: 400 ms (interface 300 ms, graphics 100 ms), 1200 triangles"]);
        let lines = log.add(t0 + Duration::from_secs(61), frame(10.0));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Frames in a minute: 100, half under 10.0 ms, 95 % under 10.0 ms, longest 400 ms"), "{lines:?}");
        assert!(lines[0].contains("1 slower than 50 ms"), "{lines:?}");
    }
}
