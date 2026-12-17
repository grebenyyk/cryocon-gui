//! How fast this instrument really ramps — and which schedule rates to
//! correct for it.
//!
//! The 22C's firmware (3.39F) advances a ramp at a fixed fraction of the
//! commanded rate: 0.84 on this unit, heating and cooling alike, in every
//! ramp ever logged. The app relies on that as a *setting*
//! (`settings::Settings::ramp_scale`) and divides commanded rates by it
//! ([`ramp_rate_marks`], [`scale_commands`]). What is left of "calibration"
//! is only an explicit check — an out-and-back leg (heat a known span at a
//! probe rate, fit the actual slope, glide back: [`plan_measurement`],
//! [`spawn`]) for the day the controller or its firmware changes.
//!
//! Why nothing is measured before a ramp any more: the leg is itself a
//! short ramp, and the first one to three minutes of any ramp are a
//! transient — from a plateau the temperature first dips and then catches
//! up faster than the ramp; from base temperature the loop rings while it
//! accelerates. A two-minute leg measured that transient instead of the
//! steady slope, and came out far from the truth.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::device::{DeviceCmd, DeviceReply, Request};
use crate::schedule::Step;

// --------------------------------------------------------------------------
// Planning (pure)
// --------------------------------------------------------------------------

/// Plan for the measurement's out-and-back leg (temperatures in K).
#[derive(Clone, Debug)]
pub struct LegPlan {
    /// where the leg begins (= where it returns to)
    pub t_start: f64,
    /// the top of the out leg: t_start + delta
    pub leg_target: f64,
    /// commanded K/min for the out leg (the probe rate)
    pub rate_cmd: f64,
    /// commanded K/min for the glide back down
    pub return_rate: f64,
    /// the app's max-setpoint clamp (the leg must stay under it)
    pub max_sp: f64,
}

/// How far the out leg has to go for a measurement, in K: through the
/// start transient, then a stretch of steady slope to fit, and a little
/// to spare — at the pace the probe is expected to actually move.
pub fn measurement_span_k() -> f64 {
    crate::settings::DEFAULT_RAMP_SCALE * PROBE_RATE * TRANSIENT_S / 60.0 + MIN_FIT_DT_K + 2.0
}

/// Plan a measurement for an instrument currently near `t_now`: heat at
/// the probe rate until there is a stretch of steady slope to fit, then
/// glide back. `None` when there is not enough room below `max_setpoint`
/// for the transient plus that stretch.
pub fn plan_measurement(t_now: f64, max_setpoint: f64) -> Option<LegPlan> {
    if max_setpoint - 1.0 - t_now < measurement_span_k() {
        return None;
    }
    Some(LegPlan {
        t_start: t_now,
        leg_target: t_now + measurement_span_k(),
        rate_cmd: PROBE_RATE,
        return_rate: RETURN_RATE,
        max_sp: max_setpoint,
    })
}

/// Least-squares slope of y vs x (x in seconds), with R^2.
/// `None` when there are too few points or no x-span.
pub fn fit_slope(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    if points.len() < 3 {
        return None;
    }
    let n = points.len() as f64;
    let sx: f64 = points.iter().map(|p| p.0).sum();
    let sy: f64 = points.iter().map(|p| p.1).sum();
    let sxx: f64 = points.iter().map(|p| p.0 * p.0).sum();
    let sxy: f64 = points.iter().map(|p| p.0 * p.1).sum();
    let denom = n * sxx - sx * sx;
    if denom.abs() < f64::EPSILON {
        return None;
    }
    let slope = (n * sxy - sx * sy) / denom;
    let intercept = (sy - slope * sx) / n;
    let my = sy / n;
    let ss_res: f64 = points
        .iter()
        .map(|p| {
            let d = p.1 - (intercept + slope * p.0);
            d * d
        })
        .sum();
    let ss_tot: f64 = points.iter().map(|p| (p.1 - my) * (p.1 - my)).sum();
    let r2 = if ss_tot > 0.0 { 1.0 - ss_res / ss_tot } else { 1.0 };
    Some((slope, r2))
}

/// Which `rate 1` steps feed a ramping `set` — heating or cooling alike,
/// the firmware's scale being the same in both directions. The bool
/// reports a ramping `set` that has no `rate` step in front of it: it
/// rides whatever rate the instrument still has stored, and the app
/// cannot tell what was meant by that — such a leg is not corrected.
pub fn ramp_rate_marks(steps: &[Step]) -> (Vec<usize>, bool) {
    let mut pending: Option<usize> = None;
    let mut marks = Vec::new();
    let mut stored_rate_ramp = false;
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Rate { loop_n: 1, .. } => pending = Some(i),
            Step::Set { loop_n: 1, typ, .. } => {
                // only a ramping loop glides at the loop's rate; a set
                // without a type keeps whatever mode the loop is in
                let ramping = typ.as_deref().is_some_and(crate::ramp::is_ramp_type);
                match (ramping, pending) {
                    (true, Some(idx)) => marks.push(idx),
                    (true, None) => stored_rate_ramp = true,
                    _ => {}
                }
                pending = None; // the rate was consumed (or orphaned)
            }
            _ => {}
        }
    }
    (marks, stored_rate_ramp)
}

/// Apply the ramp scale to the marked rates *without touching the plan*:
/// returns what to command instead for each marked `rate` step (by
/// index), plus a note per rate that actually changed (a scale of 1.0
/// changes nothing). The steps keep the K/min the user asked for — the
/// planned trajectory is drawn from those (see `crate::ramp`) — while the
/// overrides are what actually goes to the instrument.
pub fn scale_commands(
    steps: &[Step],
    marks: &[usize],
    scale: f64,
) -> (Vec<(usize, f64)>, Vec<String>) {
    let mut overrides = Vec::new();
    let mut notes = Vec::new();
    for &i in marks {
        if let Step::Rate { loop_n: 1, value_k_per_min } = &steps[i] {
            let planned = *value_k_per_min;
            let cmd = planned / scale;
            if (cmd - planned).abs() > 0.001 {
                notes.push(format!(
                    "ramp scale x{scale:.3}: rate {planned:.3} -> commanded {cmd:.3} K/min"
                ));
                overrides.push((i, cmd));
            }
        }
    }
    (overrides, notes)
}

// --------------------------------------------------------------------------
// The leg (runs on its own thread)
// --------------------------------------------------------------------------

/// What the measurement thread reports back to the UI.
pub enum CalibMsg {
    Status(String),
    /// the leg is about to command the instrument for the first time
    /// (rate/type/setpoint) — from here on, cancelling must stop heaters
    Commanded,
    /// Ok(scale) = actual slope / commanded rate
    Done(Result<f64, String>),
}

// The leg's time budget — consts so that the UI can quote them.
/// commanded K/min for the out leg. Deliberately gentle: a probe near
/// room temperature easily pegs the heater (on 2026-12-15 it sat at 98 %
/// above ~263 K already at 3.1 K/min actual), and a saturated heater
/// measures the cryostat, not the firmware.
pub const PROBE_RATE: f64 = 4.0;
/// commanded K/min for the glide back down
pub const RETURN_RATE: f64 = 8.0;
/// samples before this elapsed time are ignored. A ramp needs one to
/// three minutes to reach its steady slope — from a plateau the
/// temperature first dips and then catches up, from base temperature the
/// loop rings while it accelerates (both are in the session logs). The
/// 20 s this used to be is the whole reason short legs "calibrated
/// wrong": they fitted the transient.
pub const TRANSIENT_S: f64 = 120.0;
/// samples after the transient needed for a trustworthy fit
pub const MIN_FIT_PTS: usize = 20;
/// the temperature span the fit window must cover — the real quality
/// criterion (far above the 0.01 K sensor noise at any probe rate)
pub const MIN_FIT_DT_K: f64 = 4.0;
/// hard caps so a stuck leg cannot run forever
pub const OUT_TIMEOUT_S: f64 = 480.0;
pub const BACK_TIMEOUT_S: u64 = 360;
/// a leg anchored while the temperature is still moving fast measures
/// momentum, not the ramp — refuse above this drift (the probe moves at
/// ~3.4 K/min actual, so 2 K/min of drift is already poison)
pub const MAX_DRIFT_KMIN: f64 = 2.0;

/// Spawn the measurement leg. Always sends exactly one
/// [`CalibMsg::Done`] at the end (unless the receiver is gone).
pub fn spawn(
    leg: LegPlan,
    requests: Sender<Request>,
    msg: Sender<CalibMsg>,
    abort: std::sync::Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("ramp-scale-measurement".into())
        .spawn(move || {
            let outcome = run_leg(&leg, &requests, &msg, &abort);
            let _ = msg.send(CalibMsg::Done(outcome));
        })
        .expect("failed to spawn the measurement thread")
}

// one synchronous request to the device worker (same pattern as the
// schedule runner's `stable` step)
fn ask(requests: &Sender<Request>, cmd: DeviceCmd) -> DeviceReply {
    let (tx, rx) = std::sync::mpsc::channel();
    if requests.send(Request { cmd, reply: tx }).is_err() {
        return DeviceReply::Error("device worker is gone".into());
    }
    rx.recv().unwrap_or(DeviceReply::Error("no reply from worker".into()))
}

fn send_set(requests: &Sender<Request>, cmd: DeviceCmd) -> Result<(), String> {
    match ask(requests, cmd) {
        DeviceReply::Nak(e) | DeviceReply::Error(e) => Err(e),
        _ => Ok(()),
    }
}

fn run_leg(
    leg: &LegPlan,
    requests: &Sender<Request>,
    msg: &Sender<CalibMsg>,
    abort: &std::sync::Arc<AtomicBool>,
) -> Result<f64, String> {
    let say = |s: String| {
        let _ = msg.send(CalibMsg::Status(s));
    };

    // fresh reading: the leg starts wherever the plant actually is now.
    // The leg MUST heat — with loops off the plant just drifts toward
    // ambient and the fit would measure that drift as a "ramp".
    let snap = match ask(requests, DeviceCmd::Poll) {
        DeviceReply::Snapshot(s) => s,
        _ => return Err("cannot read the instrument".into()),
    };
    if snap.control_on == Some(false) {
        return Err(
            "loops are OFF — engage control before measuring (the leg \
             must heat)"
                .into(),
        );
    }
    let t0 = snap
        .t_a
        .ok_or_else(|| "no live temperature (channel A)".to_string())?;

    // settling check: a leg anchored mid-plunge (or mid-glide) measures
    // momentum, not the ramp. Watch a few seconds and refuse while the
    // temperature is still moving fast — with the number, so the user
    // knows what "wait" means.
    {
        say("checking that the temperature is settled...".into());
        let watch = Instant::now();
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for _ in 0..5 {
            // honor cancel even here — this is the leg's blind spot
            // otherwise (up to 5 s of no-ops)
            if abort.load(Ordering::Relaxed) {
                // nothing was commanded yet — the instrument is untouched
                return Err("aborted by user".into());
            }
            std::thread::sleep(Duration::from_secs(1));
            match ask(requests, DeviceCmd::Poll) {
                DeviceReply::Snapshot(s) => {
                    if s.control_on == Some(false) {
                        return Err("control went OFF — measurement abandoned".into());
                    }
                    if let Some(t) = s.t_a {
                        pts.push((watch.elapsed().as_secs_f64(), t));
                    }
                }
                _ => return Err("cannot read the instrument".into()),
            }
        }
        if let Some((slope, _)) = fit_slope(&pts) {
            let drift = slope * 60.0;
            if drift.abs() > MAX_DRIFT_KMIN {
                return Err(format!(
                    "temperature is moving at {drift:+.1} K/min — let it \
                     settle near a setpoint (or STOP) before measuring"
                ));
            }
        }
    }
    // keep the planned span, re-anchored (and re-clamped) to the fresh
    // start temperature
    let delta = leg.leg_target - leg.t_start;
    let target = (t0 + delta).min(leg.max_sp - 0.5);
    if target - t0 < 3.0 {
        return Err("not enough headroom below the max setpoint".into());
    }

    // ---- out leg ----------------------------------------------------
    // from here the leg owns heater state: a cancel must STOP
    let _ = msg.send(CalibMsg::Commanded);
    say(format!(
        "out leg: {t0:.1} -> {target:.1} K at commanded {:.3} K/min",
        leg.rate_cmd
    ));
    send_set(requests, DeviceCmd::SetRate { loop_n: 1, value_k_per_min: leg.rate_cmd })?;
    send_set(requests, DeviceCmd::SetLoopType { loop_n: 1, typ: "RAMPP".into() })?;
    send_set(requests, DeviceCmd::SetSetpoint { loop_n: 1, value: target })?;

    let started = Instant::now();
    let mut pts: Vec<(f64, f64)> = Vec::new(); // (elapsed s, temperature K)
    let mut saturated = false;
    let mut last_note = Instant::now();
    // set exactly once at the loop's break, returned after the back leg
    let outcome: Result<f64, String>;
    loop {
        if abort.load(Ordering::Relaxed) {
            // the UI cancel / STOP ALL sent the STOP synchronously; a
            // delayed STOP from here could kill a run launched after the
            // cancel (it did, once)
            return Err("aborted by user".into());
        }
        std::thread::sleep(Duration::from_secs(1));
        let (t, p, ctl) = match ask(requests, DeviceCmd::Poll) {
            DeviceReply::Snapshot(s) => match (s.t_a, s.power_1, s.control_on) {
                (Some(t), Some(p), ctl) => (t, p, ctl),
                _ => return Err("lost the temperature/power reading mid-leg".into()),
            },
            other => return Err(format!("poll failed: {other:?}")),
        };
        if ctl == Some(false) {
            // someone hit STOP mid-leg: there is nothing to glide back
            // with, so just give up honestly
            return Err("control went OFF mid-leg — measurement abandoned".into());
        }
        let el = started.elapsed().as_secs_f64();
        pts.push((el, t));
        if last_note.elapsed().as_secs() >= 10 {
            say(format!("out leg {el:.0} s: {t:.2} K, heater {p:.0}%"));
            last_note = Instant::now();
        }
        if p >= 99.0 {
            // the heater pegged: the slope is capability-limited, not
            // firmware-limited — measuring the firmware makes no sense here
            saturated = true;
        }
        // fit candidates: samples after the initial transient
        let fitpts: Vec<(f64, f64)> = pts
            .iter()
            .filter(|(x, _)| *x >= TRANSIENT_S)
            .copied()
            .collect();
        // the span covered is the quality criterion — a fast probe
        // covers it in seconds, a slow one takes its time
        let span_ok = fitpts.len() >= 3
            && fitpts.last().unwrap().1 - fitpts.first().unwrap().1 >= MIN_FIT_DT_K;
        if saturated && el > TRANSIENT_S + 5.0 {
            outcome = Err(format!(
                "heater saturated at {p:.0}% — the commanded rate exceeds \
                 what this temperature band can do; no measurement is \
                 possible here (try again at a lower temperature)"
            ));
            break;
        }
        if fitpts.len() >= MIN_FIT_PTS && span_ok {
            outcome = match fit_slope(&fitpts) {
                Some((slope_per_s, r2)) if r2 > 0.9 && slope_per_s > 0.005 => {
                    let scale = slope_per_s * 60.0 / leg.rate_cmd;
                    if (0.3..=1.3).contains(&scale) {
                        say(format!(
                            "fit: {:.3} K/min actual vs {:.3} commanded (R² {r2:.3})",
                            slope_per_s * 60.0,
                            leg.rate_cmd
                        ));
                        Ok(scale)
                    } else {
                        Err(format!(
                            "measured scale x{scale:.3} is not plausible — refusing it"
                        ))
                    }
                }
                Some((_, r2)) => Err(format!("slope fit unreliable (R² {r2:.3})")),
                None => Err("not enough points for a slope fit".into()),
            };
            break;
        }
        if t >= target - 0.3 {
            outcome = Err(
                "reached the leg top before enough slope data — lower the \
                 rate or raise the max setpoint"
                    .into(),
            );
            break;
        }
        if el > OUT_TIMEOUT_S {
            outcome = Err("out leg timed out".into());
            break;
        }
    }

    // ---- back leg: glide home regardless of the out leg's outcome ----
    say(format!("back leg: gliding {target:.1} -> {t0:.1} K"));
    let _ = send_set(
        requests,
        DeviceCmd::SetRate { loop_n: 1, value_k_per_min: leg.return_rate },
    );
    let _ = send_set(requests, DeviceCmd::SetSetpoint { loop_n: 1, value: t0 });
    let back = Instant::now();
    loop {
        if abort.load(Ordering::Relaxed) {
            return Err("aborted during the back leg".into());
        }
        std::thread::sleep(Duration::from_secs(2));
        if let DeviceReply::Snapshot(s) = ask(requests, DeviceCmd::Poll) {
            if let Some(t) = s.t_a {
                if (t - t0).abs() <= 0.8 {
                    say(format!("back at {t0:.1} K"));
                    break;
                }
                if last_note.elapsed().as_secs() >= 15 {
                    say(format!("back leg {:.0} s: {t:.2} K", back.elapsed().as_secs()));
                    last_note = Instant::now();
                }
            }
        }
        // a missed poll during a passive glide is not fatal
        if back.elapsed().as_secs() > BACK_TIMEOUT_S {
            say("back leg timed out — still gliding home; check the chart".into());
            break;
        }
    }
    outcome
}

// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measurement_needs_room_for_the_transient_and_the_fit() {
        // the probe should move at 0.84 x 4 = 3.36 K/min: two minutes of
        // transient (6.72 K), 4 K of steady slope, and 2 K to spare
        let leg = plan_measurement(200.0, 350.0).unwrap();
        assert!((leg.leg_target - 200.0 - 12.72).abs() < 0.01);
        assert_eq!(leg.rate_cmd, PROBE_RATE);
        assert_eq!(leg.return_rate, RETURN_RATE);
        // …and is refused when the max setpoint is closer than that
        assert!(plan_measurement(340.0, 350.0).is_none());
        assert!(plan_measurement(298.0, 350.0).is_some());
    }

    // The transient cut must be longer than any start transient in the
    // logs: the 20 s it used to be sat squarely inside the dip-and-catch-up
    // phase of a ramp started from a plateau, and inside the ringing of one
    // started from base temperature (both 60–180 s long).
    const _: () = assert!(TRANSIENT_S >= 90.0);

    #[test]
    fn slope_fit_recovers_a_known_line() {
        let pts: Vec<(f64, f64)> = (0..30).map(|i| (i as f64, 100.0 + 0.1 * i as f64)).collect();
        let (slope, r2) = fit_slope(&pts).unwrap();
        assert!((slope - 0.1).abs() < 1e-9);
        assert!(r2 > 0.999);
        assert!(fit_slope(&[(0.0, 1.0), (1.0, 2.0)]).is_none()); // too few
        assert!(fit_slope(&[(0.0, 1.0); 5]).is_none()); // no x-span
    }

    #[test]
    fn every_rate_that_feeds_a_ramp_is_marked_in_either_direction() {
        use crate::schedule::parse;
        // heat 200 -> 250, then cool 250 -> 150: the scale is the same both ways
        let steps = parse("rate 1 6\nset 1 250 RampP\nrate 1 3\nset 1 150 RampP\n").unwrap();
        let (marks, stored) = ramp_rate_marks(&steps);
        assert_eq!(marks, vec![0, 2]);
        assert!(!stored);
        // a plain set consumes the pending rate without using it
        let steps = parse("rate 1 6\nset 1 250 PID\nset 1 240 RampP\n").unwrap();
        let (marks, stored) = ramp_rate_marks(&steps);
        assert!(marks.is_empty());
        assert!(stored); // the ramping set rides the stored rate
    }

    #[test]
    fn scaling_commands_corrects_marked_rates_and_spares_the_plan() {
        use crate::schedule::parse;
        let steps = parse("rate 1 3.683\nset 1 77 RampP\nrate 1 3.683\nset 1 340 RampP\n")
            .unwrap();
        let (marks, _) = ramp_rate_marks(&steps);
        let (overrides, notes) = scale_commands(&steps, &marks, 0.84);
        assert_eq!(notes.len(), 2);
        assert_eq!(overrides.len(), 2);
        assert_eq!(overrides[0].0, 0);
        assert_eq!(overrides[1].0, 2);
        assert!((overrides[0].1 - 3.683 / 0.84).abs() < 1e-9);
        // …while the steps still say what the user wrote
        match &steps[0] {
            Step::Rate { value_k_per_min, .. } => {
                assert!((*value_k_per_min - 3.683).abs() < 1e-9)
            }
            _ => panic!("not a rate step"),
        }
        assert!(notes[0].contains("ramp scale x0.840"), "{}", notes[0]);
        // a scale of 1.0 is a no-op: no notes, no overrides
        let (overrides, notes) = scale_commands(&steps, &marks, 1.0);
        assert!(overrides.is_empty() && notes.is_empty());
    }
}
