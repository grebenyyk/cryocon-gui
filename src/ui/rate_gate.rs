//! Runs, and the explicit ramp-scale measurement.
//!
//! Every real run (schedule or quick ramp) goes through
//! [`CryoApp::gate_run`] and starts at once with the configured ramp scale
//! (`settings::Settings::ramp_scale`): commanded rates are divided by it, so
//! that ramps move at the K/min that was written. Nothing has to be decided
//! before a run — the scale is a property of the instrument, not something
//! to measure each time.
//!
//! [`CryoApp::start_scale_measurement`] is the exception: an out-and-back
//! leg (see `crate::rate_calib`) that measures the scale, for the day the
//! controller or its firmware changes. While it runs, a small window shows
//! its progress and owns the cancel (Esc, Return or the button).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

use super::{return_pressed, CryoApp, INK2, RED};
use crate::device::{DeviceCmd, DeviceReply};
use crate::rate_calib::{self, CalibMsg};
use crate::schedule::Step;

/// A run about to be launched.
#[derive(Clone, Debug)]
pub enum PendingRun {
    Schedule { steps: Vec<Step> },
    Quick { rate: f64, target: f64 },
}

/// A ramp-scale measurement in flight. Status lines arrive on the
/// channel; `commanded` flips once the leg has written to the instrument —
/// a cancel only needs to STOP the heaters after that point.
pub struct Measurement {
    rx: Receiver<CalibMsg>,
    /// set to make the leg thread give up (STOP ALL and app exit use it)
    pub(super) abort: std::sync::Arc<AtomicBool>,
    status: Vec<String>,
    started: Instant,
    /// has the leg written to the instrument yet? (then a cancel must
    /// stop the heaters — see `measurement_ui`)
    pub(super) commanded: bool,
}

impl CryoApp {
    /// Entry point for every real run (schedule or quick ramp).
    pub fn gate_run(&mut self, run: PendingRun) {
        // keyboard paths reach this past the disabled buttons, so the
        // one-run-at-a-time rule is enforced here, at the funnel
        if self.runner.is_some() {
            self.console_push(
                "ERROR: a schedule is already running — abort it first".into(),
            );
            return;
        }
        if self.measuring.is_some() {
            self.console_push(
                "ERROR: a ramp-scale measurement is running — wait for it, \
                 or cancel it first"
                    .into(),
            );
            return;
        }
        self.launch_run(run, self.ramp_scale);
    }

    /// Launch a run. The commanded rates of its ramps are divided by
    /// `scale` — as *overrides*, so that the plan keeps the rate that was
    /// asked for and only the instrument sees the corrected number.
    fn launch_run(&mut self, run: PendingRun, scale: f64) {
        match run {
            PendingRun::Quick { rate, target } => {
                let cmd = rate / scale;
                // a 'go' is an explicit command to move: engage control
                // (a cancelled measurement leaves it OFF otherwise)
                if self.control_on != Some(true) {
                    self.console_push("quick ramp: engaging control".into());
                }
                if (cmd - rate).abs() > 0.001 {
                    self.console_push(format!(
                        "quick ramp: loop1 -> {target} K (RampP) at {rate:.3} K/min — \
                         commanded {cmd:.3} (ramp scale x{scale:.3})"
                    ));
                } else {
                    self.console_push(format!(
                        "quick ramp: loop1 -> {target} K (RampP) at {rate:.3} K/min"
                    ));
                }
                let mut steps = Vec::new();
                if self.control_on != Some(true) {
                    steps.push(Step::Control);
                }
                let rate_step = steps.len(); // what the override refers to
                steps.push(Step::Rate { loop_n: 1, value_k_per_min: rate });
                steps.push(Step::Set { loop_n: 1, value: target, typ: Some("RampP".into()) });
                let overrides = if (cmd - rate).abs() > 0.001 {
                    vec![(rate_step, cmd)]
                } else {
                    Vec::new()
                };
                self.start_steps(steps, overrides, true);
            }
            PendingRun::Schedule { steps } => {
                let (marks, stored) = rate_calib::ramp_rate_marks(&steps);
                if stored {
                    self.console_push(
                        "note: a ramping 'set' has no 'rate' step in front of it — it \
                         rides the instrument's stored rate and is not corrected"
                            .into(),
                    );
                }
                let (overrides, notes) = rate_calib::scale_commands(&steps, &marks, scale);
                for note in notes {
                    self.console_push(note.clone());
                    self.csv_row(&note);
                }
                if self.start_steps(steps, overrides, true) {
                    self.console_push("schedule starting".into());
                }
            }
        }
    }

    /// Measure the ramp scale instead of trusting the setting: an
    /// out-and-back leg that heats a known span, waits for the slope to
    /// settle, fits it, and glides back.
    pub fn start_scale_measurement(&mut self) {
        if self.runner.is_some() {
            self.console_push(
                "ERROR: a schedule is running — abort it first (the leg needs \
                 the instrument)"
                    .into(),
            );
            return;
        }
        if self.measuring.is_some() {
            self.console_push("ERROR: a measurement is already running".into());
            return;
        }
        if self.link.is_none() {
            self.console_push("ERROR: not connected".into());
            return;
        }
        // the leg must heat — with loops off the plant only drifts toward
        // ambient, and the fit would measure that drift as a "ramp"
        if self.control_on != Some(true) {
            self.console_push(
                "ERROR: loops are OFF — engage control before measuring (the leg \
                 must heat)"
                    .into(),
            );
            return;
        }
        let Some(t_now) = self.snap.t_a else {
            self.console_push("ERROR: no live temperature (channel A)".into());
            return;
        };
        let Some(leg) = rate_calib::plan_measurement(t_now, self.max_setpoint) else {
            self.console_push(format!(
                "ERROR: not enough room to measure — only {:.1} K below the max \
                 setpoint {} K, and the leg heats {:.1} K",
                self.max_setpoint - 1.0 - t_now,
                self.max_setpoint,
                rate_calib::measurement_span_k(),
            ));
            return;
        };
        let req_tx = match &self.link {
            Some(link) => link.req_tx.clone(),
            None => return,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        // the leg's out-and-back ramps are a measurement, not the user's
        // schedule: nothing of them may linger as a planned line
        self.ramp = None;
        let abort = std::sync::Arc::new(AtomicBool::new(false));
        let span = leg.leg_target - leg.t_start;
        rate_calib::spawn(leg, req_tx, tx, abort.clone());
        self.console_push(format!(
            "measuring the ramp scale: {t_now:.1} -> {:.1} K at {:.0} K/min commanded, \
             waiting for the slope to settle, then back — about 7 min. The instrument \
             is HEATED meanwhile (Esc cancels).",
            t_now + span,
            rate_calib::PROBE_RATE,
        ));
        self.csv_row("ramp scale measurement starting (out-and-back leg)");
        self.measuring = Some(Measurement {
            rx,
            abort,
            status: Vec::new(),
            started: Instant::now(),
            commanded: false,
        });
    }

    /// Pump measurement messages, then render its window. Called every
    /// frame from `App::ui`.
    pub fn measurement_ui(&mut self, ctx: &egui::Context) {
        self.pump_measurement();
        let Some(Measurement { status, started, .. }) = &self.measuring else {
            return;
        };
        let mut cancel = false;
        egui::Window::new("ramp scale — measuring")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                // Esc = cancel, same as the button; Return cancels too —
                // there is no other action this window could mean
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) || return_pressed(ui) {
                    cancel = true;
                }
                let el = started.elapsed().as_secs();
                ui.label(format!(
                    "measuring how fast the instrument really ramps ({}:{:02} elapsed)",
                    el / 60,
                    el % 60
                ));
                egui::ScrollArea::vertical()
                    .max_height(140.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in status {
                            ui.monospace(egui::RichText::new(line).small());
                        }
                    });
                ui.label(
                    egui::RichText::new(
                        "Esc, Return or the button cancels — the heaters are stopped at once",
                    )
                    .small()
                    .color(INK2),
                );
                if ui.button(egui::RichText::new("cancel").color(RED)).clicked() {
                    cancel = true;
                }
            });
        if cancel {
            // the window closes NOW; the leg thread sees the flag on its
            // next poll and never STOPs by itself
            if let Some(m) = self.measuring.take() {
                m.abort.store(true, Ordering::Relaxed);
                if m.commanded {
                    // the leg has written to the instrument: remove heat
                    // NOW, synchronously
                    match self.ask(DeviceCmd::Stop) {
                        Some(DeviceReply::Ok) => {
                            self.console_push(
                                "ramp scale measurement cancelled — stopping heaters"
                                    .into(),
                            );
                        }
                        Some(DeviceReply::Nak(e)) | Some(DeviceReply::Error(e)) => {
                            self.console_push(format!(
                                "ERROR: measurement cancelled, but STOP failed ({e}) — \
                                 check the instrument"
                            ));
                        }
                        _ => self.console_push(
                            "ERROR: measurement cancelled; STOP got no reply — check \
                             the instrument"
                                .into(),
                        ),
                    }
                } else {
                    // cancelled before anything was commanded: the
                    // instrument is exactly as it was
                    self.console_push(
                        "ramp scale measurement cancelled — nothing was changed".into(),
                    );
                }
                self.console_push(format!(
                    "the ramp scale stays x{:.3}",
                    self.ramp_scale
                ));
                self.csv_row("ramp scale measurement cancelled");
            }
        }
    }

    /// Receive measurement messages into UI state; a `Done` stores the
    /// measured scale (or says why it failed).
    fn pump_measurement(&mut self) {
        // NB: receive into owned values first — the borrow of the channel
        // must end before `self` is mutated.
        let mut lines = Vec::new();
        let mut done: Option<Result<f64, String>> = None;
        let mut commanded_now = false;
        if let Some(Measurement { rx, .. }) = &self.measuring {
            loop {
                match rx.try_recv() {
                    Ok(CalibMsg::Commanded) => commanded_now = true,
                    Ok(CalibMsg::Status(line)) => lines.push(line),
                    Ok(CalibMsg::Done(res)) => {
                        done = Some(res);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        done = Some(Err("the measurement thread ended unexpectedly".into()));
                        break;
                    }
                }
            }
        }
        if commanded_now {
            if let Some(m) = &mut self.measuring {
                m.commanded = true;
            }
        }
        if !lines.is_empty() {
            // echo to the console too — the window is ephemeral, and the
            // console is where post-mortems happen
            for line in &lines {
                self.console_push(line.clone());
            }
            if let Some(m) = &mut self.measuring {
                m.status.extend(lines);
                if m.status.len() > 60 {
                    m.status.drain(..m.status.len() - 60);
                }
            }
        }
        if let Some(res) = done {
            // the window closes with the result
            if self.measuring.take().is_some() {
                match res {
                    Ok(scale) => {
                        let old = self.ramp_scale;
                        self.set_ramp_scale(scale);
                        let at_k = self.snap.t_a.unwrap_or(0.0);
                        let msg = format!(
                            "ramp scale measured: x{scale:.3} at {at_k:.0} K — saved \
                             (was x{old:.3}); commanded rates are divided by it"
                        );
                        self.console_push(msg.clone());
                        self.csv_row(&msg);
                        if (scale - crate::settings::DEFAULT_RAMP_SCALE).abs() > 0.05 {
                            self.console_push(
                                "note: that is far from the x0.840 measured on this \
                                 unit so far — if the leg started right after a \
                                 setpoint change, or the heater was pegged, measure \
                                 again from a settled plateau"
                                    .into(),
                                );
                        }
                    }
                    Err(why) => {
                        if why.starts_with("aborted") {
                            self.console_push(format!(
                                "ramp scale measurement cancelled — the setting is \
                                 unchanged (x{:.3})",
                                self.ramp_scale
                            ));
                            self.csv_row("ramp scale measurement cancelled");
                        } else {
                            self.console_push(format!(
                                "ERROR: ramp-scale measurement failed: {why} — the \
                                 setting is unchanged (x{:.3})",
                                self.ramp_scale
                            ));
                            self.csv_row("ramp scale measurement failed");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use egui::{Event, FullOutput, RawInput};

    /// Headless egui frame: nothing to upload textures to, so clear them.
    fn frame(ctx: &egui::Context, raw: RawInput, ui_fn: impl FnMut(&mut egui::Ui)) {
        let mut out: FullOutput = ctx.run_ui(raw, ui_fn);
        out.textures_delta.clear();
    }

    fn esc_input() -> RawInput {
        let mut raw = RawInput::default();
        raw.events.push(Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        raw
    }

    /// Esc pressed must be visible to a Window closure via
    /// ui.input(key_pressed) — the exact pattern the cancel paths use.
    /// This pins the framework behavior our dialogs rely on.
    #[test]
    fn escape_reaches_window_closures() {
        let ctx = egui::Context::default();
        let mut saw_escape = false;
        frame(&ctx, esc_input(), |ui| {
            let ctx = ui.ctx().clone();
            egui::Window::new("w").show(&ctx, |ui| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    saw_escape = true;
                }
            });
        });
        assert!(saw_escape, "Window closure did not see Escape");
    }

    /// The dialog Esc must fire even while a text field elsewhere holds
    /// focus (egui windows never steal keyboard focus).
    #[test]
    fn escape_visible_even_with_focused_text_edit() {
        let ctx = egui::Context::default();
        // frame 1: focus a text edit
        frame(&ctx, RawInput::default(), |ui| {
            ui.text_edit_singleline(&mut String::from("x"));
        });
        // frame 2: Escape arrives while that edit still has focus
        let mut saw_escape = false;
        frame(&ctx, esc_input(), |ui| {
            ui.text_edit_singleline(&mut String::from("x"));
            let ctx = ui.ctx().clone();
            egui::Window::new("w").show(&ctx, |ui| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    saw_escape = true;
                }
            });
        });
        assert!(saw_escape, "Escape lost while a text edit held focus");
    }
}
