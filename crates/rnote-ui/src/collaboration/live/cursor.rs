use std::time::{Duration, Instant};

const INTERPOLATION: Duration = Duration::from_millis(40);
const IDLE: Duration = Duration::from_secs(3);
const FADE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct Cursor {
    from: [f64; 2],
    target: [f64; 2],
    moved: Instant,
    last_frame: Option<([f64; 2], f64)>,
}

impl Cursor {
    pub(super) fn new(target: [f64; 2], now: Instant) -> Self {
        Self {
            from: target,
            target,
            moved: now,
            last_frame: None,
        }
    }

    pub(super) fn move_to(&mut self, target: [f64; 2], now: Instant) -> bool {
        if target == self.target {
            return false;
        }
        self.from = self.sample(now).map_or(target, |(position, _)| position);
        self.target = target;
        self.moved = now;
        true
    }

    /// Interpolate from the last displayed trajectory rather than jumping to the last packet.
    pub(super) fn sample(&self, now: Instant) -> Option<([f64; 2], f64)> {
        let elapsed = now.saturating_duration_since(self.moved);
        if elapsed >= IDLE + FADE {
            return None;
        }
        let fraction = (elapsed.as_secs_f64() / INTERPOLATION.as_secs_f64()).min(1.0);
        let position = if fraction < 1.0 {
            std::array::from_fn(|i| self.from[i] + (self.target[i] - self.from[i]) * fraction)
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
        let mut cursor = Cursor::new([0.0, 0.0], start);
        cursor.move_to([10.0, 20.0], start);
        let mid = start + Duration::from_millis(20);
        assert_eq!(cursor.sample(mid), Some(([5.0, 10.0], 1.0)));
        cursor.move_to([-5.0, 30.0], mid);
        assert_eq!(cursor.sample(mid), Some(([5.0, 10.0], 1.0)));
        assert_eq!(
            cursor.sample(mid + INTERPOLATION / 2),
            Some(([0.0, 20.0], 1.0))
        );
        assert_eq!(
            cursor.sample(mid + INTERPOLATION),
            Some(([-5.0, 30.0], 1.0))
        );
    }

    #[test]
    fn unchanged_heartbeats_do_not_revive_or_extend_the_fade() {
        let start = Instant::now();
        let point = [3.0, 4.0];
        let mut cursor = Cursor::new(point, start);
        assert!(cursor.advance_frame(start));
        cursor.move_to(point, start + Duration::from_secs(2));
        assert!(!cursor.advance_frame(start + IDLE));
        let fading = start + IDLE + FADE / 2;
        cursor.move_to(point, fading);
        assert_eq!(cursor.sample(fading), Some((point, 0.5)));
        assert!(cursor.advance_frame(fading));
        let gone = start + IDLE + FADE;
        assert!(cursor.advance_frame(gone));
        assert_eq!(cursor.sample(gone), None);
        cursor.move_to(point, gone + FADE);
        assert!(!cursor.advance_frame(gone + FADE));
        cursor.move_to([5.0, 6.0], gone + FADE);
        assert_eq!(cursor.sample(gone + FADE), Some(([5.0, 6.0], 1.0)));
    }
}
