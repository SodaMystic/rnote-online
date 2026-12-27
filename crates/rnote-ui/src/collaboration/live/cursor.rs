use super::super::ws_proto::Tool;
use std::time::{Duration, Instant};

const MIN_INTERPOLATION_MS: f64 = 20.0;
const MAX_INTERPOLATION_MS: f64 = 120.0;
const DEFAULT_INTERPOLATION_MS: f64 = 40.0;
const EWMA_ALPHA: f64 = 0.25;
const IDLE: Duration = Duration::from_secs(3);
const FADE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct Cursor {
    from: [f64; 2],
    target: [f64; 2],
    moved: Instant,
    last_packet: Option<Instant>,
    interp_ms: f64,
    tool: Tool,
    width: f32,
    last_frame: Option<([f64; 2], f64)>,
}

impl Cursor {
    pub(super) fn new(target: [f64; 2], tool: Tool, width: f32, now: Instant) -> Self {
        Self {
            from: target,
            target,
            moved: now,
            last_packet: Some(now),
            interp_ms: DEFAULT_INTERPOLATION_MS,
            tool,
            width,
            last_frame: None,
        }
    }

    pub(super) fn tool(&self) -> Tool {
        self.tool
    }

    pub(super) fn width(&self) -> f32 {
        self.width
    }

    pub(super) fn set_tool(&mut self, tool: Tool) -> bool {
        if self.tool == tool {
            return false;
        }
        self.tool = tool;
        true
    }

    pub(super) fn set_tool_and_width(&mut self, tool: Tool, width: f32) -> bool {
        let width_changed =
            (self.width - width).abs() > 0.05 || (self.width == 0.0) != (width == 0.0);
        let changed = self.tool != tool || width_changed;
        if changed {
            self.tool = tool;
            if width_changed {
                self.width = width;
            }
        }
        changed
    }

    #[cfg(test)]
    pub(super) fn interpolation_duration(&self) -> Duration {
        Duration::from_secs_f64(self.interp_ms / 1000.0)
    }

    pub(super) fn move_to(
        &mut self,
        target: [f64; 2],
        tool: Tool,
        width: f32,
        now: Instant,
    ) -> bool {
        let style_changed = self.set_tool_and_width(tool, width);
        if target == self.target {
            return style_changed;
        }
        // Sample the active trajectory BEFORE updating `interp_ms` so retargeting is C0-continuous.
        self.from = self.sample(now).map_or(target, |(position, _)| position);
        if let Some(prev) = self.last_packet {
            let dt_ms = now.saturating_duration_since(prev).as_secs_f64() * 1000.0;
            // Ignore zero-delta bursts and idle pauses so cadence EWMA tracks live network jitter.
            if (1.0..=500.0).contains(&dt_ms) {
                self.interp_ms = (self.interp_ms * (1.0 - EWMA_ALPHA) + dt_ms * EWMA_ALPHA)
                    .clamp(MIN_INTERPOLATION_MS, MAX_INTERPOLATION_MS);
            }
        }
        self.last_packet = Some(now);
        self.target = target;
        self.moved = now;
        true
    }

    /// Smooth ease-out interpolation over an adaptive packet-cadence window.
    pub(super) fn sample(&self, now: Instant) -> Option<([f64; 2], f64)> {
        let elapsed = now.saturating_duration_since(self.moved);
        if elapsed >= IDLE + FADE {
            return None;
        }
        let dur_secs = (self.interp_ms / 1000.0).max(0.001);
        let t = (elapsed.as_secs_f64() / dur_secs).min(1.0);
        let position = if t < 1.0 {
            let ease = 1.0 - (1.0 - t) * (1.0 - t);
            std::array::from_fn(|i| self.from[i] + (self.target[i] - self.from[i]) * ease)
        } else {
            self.target
        };
        let opacity = 1.0 - elapsed.saturating_sub(IDLE).as_secs_f64() / FADE.as_secs_f64();
        Some((position, opacity))
    }

    pub(super) fn advance_frame(&mut self, now: Instant) -> bool {
        let frame = self.sample(now);
        let changed = frame != self.last_frame;
        self.last_frame = frame;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retargets_continuously_midway_through_a_frame_sequence() {
        let start = Instant::now();
        let mut cursor = Cursor::new([0.0, 0.0], Tool::Brush, 0.0, start);
        cursor.move_to([10.0, 20.0], Tool::Brush, 0.0, start);
        let mid = start + Duration::from_millis(20);
        // At t = 0.5 of 40ms default window, quadratic ease-out is 1 - 0.5^2 = 0.75.
        let (mid_pos, mid_alpha) = cursor.sample(mid).unwrap();
        assert!((mid_pos[0] - 7.5).abs() < 1e-6);
        assert!((mid_pos[1] - 15.0).abs() < 1e-6);
        assert_eq!(mid_alpha, 1.0);

        cursor.move_to([-5.0, 30.0], Tool::Brush, 0.0, mid);
        // Retargeting starts seamlessly from the exact current sampled position.
        assert_eq!(cursor.sample(mid), Some((mid_pos, 1.0)));

        let dur = cursor.interpolation_duration();
        let (half_pos, _) = cursor.sample(mid + dur / 2).unwrap();
        assert!((half_pos[0] - (mid_pos[0] + (-5.0 - mid_pos[0]) * 0.75)).abs() < 1e-4);
        assert!((half_pos[1] - (mid_pos[1] + (30.0 - mid_pos[1]) * 0.75)).abs() < 1e-4);
        assert_eq!(cursor.sample(mid + dur), Some(([-5.0, 30.0], 1.0)));
    }

    #[test]
    fn unchanged_heartbeats_do_not_revive_or_extend_the_fade() {
        let start = Instant::now();
        let point = [3.0, 4.0];
        let mut cursor = Cursor::new(point, Tool::Brush, 0.0, start);
        assert!(cursor.advance_frame(start));
        cursor.move_to(point, Tool::Brush, 0.0, start + Duration::from_secs(2));
        assert!(!cursor.advance_frame(start + IDLE));
        let fading = start + IDLE + FADE / 2;
        cursor.move_to(point, Tool::Brush, 0.0, fading);
        assert_eq!(cursor.sample(fading), Some((point, 0.5)));
        assert!(cursor.advance_frame(fading));
        let gone = start + IDLE + FADE;
        assert!(cursor.advance_frame(gone));
        assert_eq!(cursor.sample(gone), None);
        cursor.move_to(point, Tool::Brush, 0.0, gone + FADE);
        assert!(!cursor.advance_frame(gone + FADE));
        cursor.move_to([5.0, 6.0], Tool::Brush, 0.0, gone + FADE);
        assert_eq!(cursor.sample(gone + FADE), Some(([5.0, 6.0], 1.0)));
    }

    #[test]
    fn adaptive_window_and_tool_state() {
        let mut t = Instant::now();
        let mut cursor = Cursor::new([0.0, 0.0], Tool::Brush, 2.0, t);
        assert_eq!(cursor.tool(), Tool::Brush);
        assert_eq!(cursor.width(), 2.0);

        // Fast 16ms packets pull the interpolation window down toward 20ms floor.
        for i in 1..=20 {
            t += Duration::from_millis(16);
            cursor.move_to([i as f64, 0.0], Tool::Highlighter, 12.0, t);
        }
        assert_eq!(cursor.tool(), Tool::Highlighter);
        assert_eq!(cursor.width(), 12.0);
        let fast_ms = cursor.interpolation_duration().as_secs_f64() * 1000.0;
        assert!(
            (20.0..=25.0).contains(&fast_ms),
            "expected fast window near 20ms, got {fast_ms}ms"
        );

        // Slower 180ms packets pull the window up, clamped at 120ms ceiling.
        for i in 1..=20 {
            t += Duration::from_millis(180);
            cursor.move_to([100.0 + i as f64, 0.0], Tool::Eraser, 24.0, t);
        }
        assert_eq!(cursor.tool(), Tool::Eraser);
        assert_eq!(cursor.width(), 24.0);
        let slow_ms = cursor.interpolation_duration().as_secs_f64() * 1000.0;
        assert!(
            (110.0..=120.0).contains(&slow_ms),
            "expected slow window near 120ms, got {slow_ms}ms"
        );

        // Tool-only / width-only updates without coordinate change follow the 0.05 threshold.
        let pos = cursor.target;
        assert!(!cursor.move_to(pos, Tool::Eraser, 24.02, t));
        assert!(cursor.move_to(pos, Tool::Eraser, 24.5, t));
        assert_eq!(cursor.width(), 24.5);
        assert!(cursor.move_to(pos, Tool::Typewriter, 0.0, t));
        assert_eq!(cursor.tool(), Tool::Typewriter);
        assert_eq!(cursor.width(), 0.0);
        assert!(!cursor.move_to(pos, Tool::Typewriter, 0.0, t));
        assert!(cursor.set_tool_and_width(Tool::Brush, 5.0));
        assert_eq!(cursor.tool(), Tool::Brush);
        assert_eq!(cursor.width(), 5.0);
        assert!(!cursor.set_tool_and_width(Tool::Brush, 5.03));
    }
}
