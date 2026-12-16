//! The *planned* temperature of the ramp under way: what the instrument
//! should be reading now if it were keeping the schedule it was given.
//!
//! The controller reports only the final target (`LOOP 1:SETP?`), and its
//! own gliding ramp point cannot be read over the remote interface (the
//! front panel shows it as "Ramp Pt"; `LOOP n:RAMP?` only answers ON or
//! OFF). So the app keeps its own model of the plan: a ramp starts where
//! the temperature was when the `set` went out and moves at the planned
//! rate until it reaches the target.
//!
//! The distance between this line and the measured temperature is the lag
//! (or lead) of the real system, and it is worth showing: on 2026-12-15 a
//! schedule ran 19 % long on both of its legs — the firmware glides at
//! ~0.84× the commanded rate, on cooling as well as heating — and nothing
//! on screen said so until the run was over.

use std::time::SystemTime;

/// Loop types that glide to their setpoint at the loop's ramp rate (the
/// User's Guide's "Temperature Ramping"). Every other type applies its
/// setpoint at once and has no trajectory to plan.
pub fn is_ramp_type(typ: &str) -> bool {
    matches!(typ.to_ascii_lowercase().as_str(), "rampp" | "rampt")
}

/// One ramp the app has commanded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlannedRamp {
    /// the temperature when the `set` command went out, K
    pub t_start: f64,
    /// — and the moment it went out
    pub at: SystemTime,
    /// where the ramp is heading, K
    pub target: f64,
    /// the planned rate, K/min (always positive)
    pub rate_k_per_min: f64,
}

impl PlannedRamp {
    /// A ramp that leaves `t_start` at `at`, heading for `target`.
    pub fn new(t_start: f64, at: SystemTime, target: f64, rate_k_per_min: f64) -> Self {
        Self {
            t_start,
            at,
            target,
            rate_k_per_min: rate_k_per_min.abs(),
        }
    }

    /// The planned temperature at `now`: `t_start`, moving linearly at the
    /// planned rate, and resting at `target` once it has arrived there.
    pub fn planned(&self, now: SystemTime) -> f64 {
        // a `now` from before the start simply means "not moving yet"
        let minutes = now
            .duration_since(self.at)
            .map(|d| d.as_secs_f64() / 60.0)
            .unwrap_or(0.0);
        let travelled = self.rate_k_per_min * minutes;
        if self.target >= self.t_start {
            (self.t_start + travelled).min(self.target)
        } else {
            (self.t_start - travelled).max(self.target)
        }
    }

    /// How far the measured temperature is behind the plan, in K.
    /// Positive: it still has that far to go. Negative: it is ahead of
    /// schedule — which a cooling cryostat easily is, because nothing but
    /// the heater holds it back to a slow ramp.
    pub fn behind_k(&self, now: SystemTime, t_measured: f64) -> f64 {
        let direction = if self.target >= self.t_start { 1.0 } else { -1.0 };
        (self.planned(now) - t_measured) * direction
    }

    /// True while the instrument still reports this ramp's target as its
    /// setpoint. A setpoint changed elsewhere (front panel, web page) means
    /// this plan is no longer the one being followed — better to show
    /// nothing than a line nobody is running.
    pub fn matches_setpoint(&self, setpoint: Option<f64>) -> bool {
        setpoint.is_some_and(|sp| (sp - self.target).abs() <= 0.05)
    }
}

// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const T0: SystemTime = SystemTime::UNIX_EPOCH; // any fixed instant will do

    fn minutes(m: u64) -> SystemTime {
        T0 + Duration::from_secs(m * 60)
    }

    #[test]
    fn a_heating_ramp_moves_at_its_rate_and_stops_at_the_target() {
        let ramp = PlannedRamp::new(77.0, T0, 340.0, 3.683);
        assert!((ramp.planned(minutes(0)) - 77.0).abs() < 1e-9);
        assert!((ramp.planned(minutes(10)) - 113.83).abs() < 1e-9);
        assert!((ramp.planned(minutes(60)) - 297.98).abs() < 1e-9);
        // 263 K at 3.683 K/min takes ~71.4 min; afterwards it rests
        assert!((ramp.planned(minutes(80)) - 340.0).abs() < 1e-9);
        assert!((ramp.planned(minutes(600)) - 340.0).abs() < 1e-9);
        // before the start: not moving yet
        assert!((ramp.planned(T0 - Duration::from_secs(30)) - 77.0).abs() < 1e-9);
    }

    #[test]
    fn a_cooling_ramp_goes_the_other_way() {
        let ramp = PlannedRamp::new(298.0, T0, 77.0, 3.683);
        assert!((ramp.planned(minutes(10)) - 261.17).abs() < 1e-9);
        assert!((ramp.planned(minutes(60)) - 77.02).abs() < 1e-9);
        assert!((ramp.planned(minutes(90)) - 77.0).abs() < 1e-9);
    }

    #[test]
    fn behind_is_signed_along_the_direction_of_travel() {
        // heating: below the plan = still has that far to go
        let heating = PlannedRamp::new(77.0, T0, 340.0, 3.683);
        assert!((heating.behind_k(minutes(10), 110.0) - 3.83).abs() < 1e-9);
        assert!((heating.behind_k(minutes(10), 115.0) - (-1.17)).abs() < 1e-9);
        // cooling: ABOVE the plan = behind (it has not cooled far enough)
        let cooling = PlannedRamp::new(298.0, T0, 77.0, 3.683);
        assert!((cooling.behind_k(minutes(10), 265.0) - 3.83).abs() < 1e-9);
        assert!((cooling.behind_k(minutes(10), 260.0) - (-1.17)).abs() < 1e-9);
    }

    #[test]
    fn a_negative_rate_means_the_same_ramp() {
        assert_eq!(
            PlannedRamp::new(77.0, T0, 340.0, -3.683),
            PlannedRamp::new(77.0, T0, 340.0, 3.683)
        );
    }

    #[test]
    fn the_plan_is_only_valid_while_the_instrument_shares_its_target() {
        let ramp = PlannedRamp::new(77.0, T0, 340.0, 3.683);
        assert!(ramp.matches_setpoint(Some(340.0)));
        assert!(ramp.matches_setpoint(Some(340.02)));
        assert!(!ramp.matches_setpoint(Some(300.0))); // changed elsewhere
        assert!(!ramp.matches_setpoint(None)); // no answer
    }

    #[test]
    fn only_the_ramping_loop_types_glide() {
        assert!(is_ramp_type("RampP"));
        assert!(is_ramp_type("rampt"));
        assert!(!is_ramp_type("PID"));
        assert!(!is_ramp_type("Man"));
    }
}
