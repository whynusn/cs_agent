//! Fluent-inspired motion primitives shared by the overlay UI.
//!
//! Durations follow WinUI 3's standard animation resources:
//! ControlNormalAnimationDuration = 250ms, ControlFast = 167ms,
//! ControlFaster = 83ms. Entering uses fast-out-slow-in, exiting uses
//! slow-out-fast-in, matching Fluent motion guidance.

use std::time::{Duration, Instant};

pub const DURATION_NORMAL_MS: u64 = 250;
pub const DURATION_FAST_MS: u64 = 167;
pub const DURATION_FASTER_MS: u64 = 83;
pub const FRAME_INTERVAL_MS: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Easing {
    /// Fast out, slow in: cubic-bezier(0, 0, 0, 1). Use for enter/expand.
    Enter,
    /// Slow out, fast in: cubic-bezier(1, 0, 1, 1). Use for exit/collapse.
    Exit,
    /// Symmetric ease-in-out for focus/preview transitions.
    Standard,
    Linear,
}

impl Easing {
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            // Approximates cubic-bezier(0, 0, 0, 1): quick launch, soft landing.
            Self::Enter => 1.0 - (1.0 - t).powi(4),
            // Approximates cubic-bezier(1, 0, 1, 1): accelerate away.
            Self::Exit => t.powi(4),
            Self::Standard => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            Self::Linear => t,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Motion {
    value: f32,
    from: f32,
    to: f32,
    started: Instant,
    duration_ms: u64,
    easing: Easing,
}

impl Motion {
    pub fn new(initial: f32) -> Self {
        Self {
            value: initial,
            from: initial,
            to: initial,
            started: Instant::now(),
            duration_ms: 0,
            easing: Easing::Standard,
        }
    }

    pub fn value(&self) -> f32 {
        self.value
    }

    pub fn target(&self) -> f32 {
        self.to
    }

    pub fn is_settled(&self) -> bool {
        (self.value - self.to).abs() < 0.001
    }

    /// Retarget from the current value so interruptions never jump.
    pub fn set_target(&mut self, to: f32, duration_ms: u64, easing: Easing, now: Instant) {
        if (self.to - to).abs() < 0.001 && (self.value - to).abs() < 0.001 {
            return;
        }
        self.from = self.value;
        self.to = to;
        self.duration_ms = duration_ms;
        self.easing = easing;
        self.started = now;
    }

    /// Advance the animation; returns true while a frame is still needed.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.is_settled() {
            return false;
        }
        if self.duration_ms == 0 {
            self.value = self.to;
            return false;
        }
        let elapsed = now.saturating_duration_since(self.started).as_millis() as u64;
        let t = if elapsed >= self.duration_ms {
            1.0
        } else {
            elapsed as f32 / self.duration_ms as f32
        };
        self.value = self.from + (self.to - self.from) * self.easing.apply(t);
        if t >= 1.0 {
            self.value = self.to;
        }
        !self.is_settled()
    }

    pub fn settle(&mut self) {
        self.value = self.to;
    }
}

/// Linearly interpolate two packed RGB colors (COLORREF is 0x00BBGGRR).
pub fn mix_rgb(from: u32, to: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |shift: u32| {
        let a = (from >> shift) & 0xff;
        let b = (to >> shift) & 0xff;
        ((a as f32 + (b as f32 - a as f32) * t).round() as u32) & 0xff
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

/// Pulsing status indicator: 0.0..1.0 over the given period.
pub fn pulse(now: Instant, period: Duration) -> f32 {
    let nanos = now.elapsed().as_nanos() as u64;
    let period_nanos = period.as_nanos().max(1) as u64;
    let phase = (nanos % period_nanos) as f32 / period_nanos as f32;
    0.5 - 0.5 * (std::f32::consts::TAU * phase).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_and_exit_easings_match_fluent_direction() {
        assert!(Easing::Enter.apply(0.15) > 0.15);
        assert!(Easing::Exit.apply(0.15) < 0.15);
        assert!(Easing::Enter.apply(0.85) > Easing::Linear.apply(0.85));
        assert_eq!(Easing::Enter.apply(0.0), 0.0);
        assert_eq!(Easing::Enter.apply(1.0), 1.0);
        assert_eq!(Easing::Exit.apply(1.0), 1.0);
    }

    #[test]
    fn motion_interruption_continues_from_current_value() {
        let now = Instant::now();
        let mut motion = Motion::new(0.0);
        motion.set_target(1.0, DURATION_NORMAL_MS, Easing::Enter, now);
        assert!(motion.tick(now + Duration::from_millis(100)));
        let midpoint = motion.value();
        assert!(midpoint > 0.0 && midpoint < 1.0);
        motion.set_target(
            0.0,
            DURATION_FAST_MS,
            Easing::Exit,
            now + Duration::from_millis(100),
        );
        assert_eq!(motion.value(), midpoint);
        assert!(motion.tick(now + Duration::from_millis(200)));
        assert!(!motion.tick(now + Duration::from_millis(300)));
        assert_eq!(motion.value(), 0.0);
    }

    #[test]
    fn mix_rgb_interpolates_channels() {
        assert_eq!(mix_rgb(0x000000, 0xffffff, 0.0), 0x000000);
        assert_eq!(mix_rgb(0x000000, 0xffffff, 1.0), 0xffffff);
        assert_eq!(mix_rgb(0x000000, 0x0000ff, 0.5), 0x000080);
    }
}
