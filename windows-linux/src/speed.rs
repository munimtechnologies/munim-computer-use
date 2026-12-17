//! How long an action waits for the agent pointer.
//!
//! The agent pointer flies to each target so the person watching can see where
//! the agent acts. Waiting for it to land was most of a click (120–450 ms), so
//! the pace is a setting, `COMPUTER_USE_SPEED` (or the embedder's prefixed
//! equivalent), the same three values as the macOS server:
//!
//! - `smooth`: the original flight, and actions wait for it to land;
//! - `fast` (the default): a shorter flight (60–180 ms) that actions still wait for;
//! - `fastest`: the same short flight, but actions never wait; the pointer
//!   catches up while the action is already running.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Smooth,
    Fast,
    Fastest,
}

impl Speed {
    /// Unknown or missing values mean `fast`.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|value| value.trim().to_ascii_lowercase()).as_deref() {
            Some("smooth") => Self::Smooth,
            Some("fastest") => Self::Fastest,
            _ => Self::Fast,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Fast => "fast",
            Self::Fastest => "fastest",
        }
    }

    /// How long the pointer takes to fly `distance` points.
    pub fn flight_seconds(self, distance: f64) -> f64 {
        match self {
            Self::Smooth => (0.10 + distance / 1800.0).clamp(0.12, 0.45),
            Self::Fast | Self::Fastest => (0.05 + distance / 4000.0).clamp(0.06, 0.18),
        }
    }

    /// How long an action waits after sending the pointer from `from` to
    /// (`x`, `y`). `from` is None when the pointer is not on screen yet.
    pub fn wait_micros(self, from: Option<(f64, f64)>, x: f64, y: f64) -> u64 {
        let seconds = match (self, from) {
            (Self::Fastest, _) => 0.0,
            (Self::Smooth, None) => 0.10,
            (Self::Fast, None) => 0.03,
            (_, Some((fx, fy))) => {
                let distance = (x - fx).hypot(y - fy);
                match self {
                    Self::Smooth if distance < 2.0 => 0.06,
                    Self::Smooth => self.flight_seconds(distance) + 0.05,
                    _ if distance < 2.0 => 0.0,
                    _ => self.flight_seconds(distance) + 0.02,
                }
            }
        };
        (seconds * 1_000_000.0) as u64
    }
}

/// The pace this process runs at, read once.
pub fn current() -> Speed {
    static SPEED: OnceLock<Speed> = OnceLock::new();
    *SPEED.get_or_init(|| Speed::parse(crate::identity::env_var("SPEED").as_deref()))
}

#[cfg(test)]
mod tests {
    use super::Speed;

    #[test]
    fn unknown_and_missing_values_mean_fast() {
        assert_eq!(Speed::parse(None), Speed::Fast);
        assert_eq!(Speed::parse(Some("warp")), Speed::Fast);
        assert_eq!(Speed::parse(Some(" Smooth ")), Speed::Smooth);
        assert_eq!(Speed::parse(Some("FASTEST")), Speed::Fastest);
    }

    #[test]
    fn smooth_keeps_the_original_flight() {
        assert_eq!(Speed::Smooth.flight_seconds(0.0), 0.12);
        assert_eq!(Speed::Smooth.flight_seconds(10_000.0), 0.45);
        assert_eq!(Speed::Smooth.wait_micros(None, 0.0, 0.0), 100_000);
        assert_eq!(Speed::Smooth.wait_micros(Some((0.0, 0.0)), 1.0, 0.0), 60_000);
        // 0.10 + 900/1800 = 0.60 → capped at 0.45, plus 0.05.
        assert_eq!(Speed::Smooth.wait_micros(Some((0.0, 0.0)), 900.0, 0.0), 500_000);
    }

    #[test]
    fn fast_flies_shorter_and_still_waits_for_it() {
        assert_eq!(Speed::Fast.flight_seconds(0.0), 0.06);
        assert_eq!(Speed::Fast.flight_seconds(10_000.0), 0.18);
        assert_eq!(Speed::Fast.wait_micros(None, 0.0, 0.0), 30_000);
        assert_eq!(Speed::Fast.wait_micros(Some((5.0, 5.0)), 5.0, 6.0), 0);
        // 0.05 + 400/4000 = 0.15, plus 0.02.
        assert_eq!(Speed::Fast.wait_micros(Some((0.0, 0.0)), 400.0, 0.0), 170_000);
        assert!(Speed::Fast.wait_micros(Some((0.0, 0.0)), 1500.0, 0.0) < Speed::Smooth.wait_micros(Some((0.0, 0.0)), 1500.0, 0.0));
    }

    #[test]
    fn fastest_never_waits_but_flies_like_fast() {
        assert_eq!(Speed::Fastest.wait_micros(None, 0.0, 0.0), 0);
        assert_eq!(Speed::Fastest.wait_micros(Some((0.0, 0.0)), 1500.0, 900.0), 0);
        assert_eq!(Speed::Fastest.flight_seconds(400.0), Speed::Fast.flight_seconds(400.0));
    }
}
