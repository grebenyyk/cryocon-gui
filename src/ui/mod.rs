//! The application: state, top bar, connection banner, and the eframe
//! glue. Panel contents live in the sibling modules ([`live`],
//! [`schedule_ui`]) as extra `impl CryoApp` blocks.

pub mod live;
pub mod rate_gate;
pub mod schedule_ui;

use rate_gate::Measurement;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::SystemTime;

use crate::device::{DeviceCmd, DeviceEvent, DeviceReply, LinkError, Request, Snapshot, Worker};
use crate::logging::CsvLog;
use crate::platform::Awake;
use crate::ramp::{is_ramp_type, PlannedRamp};
use crate::schedule::{self, Progress, Step};
use crate::settings::Settings;

/// Palette (light) — kept in one place so the panels stay consistent.
pub const BLUE: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x78, 0xd6);
pub const ORANGE: egui::Color32 = egui::Color32::from_rgb(0xeb, 0x68, 0x34);
pub const MUTED: egui::Color32 = egui::Color32::from_rgb(0x89, 0x87, 0x81);
pub const INK2: egui::Color32 = egui::Color32::from_rgb(0x52, 0x51, 0x4e);
pub const RED: egui::Color32 = egui::Color32::from_rgb(0xd0, 0x3b, 0x3b);
pub const GREEN: egui::Color32 = egui::Color32::from_rgb(0x0c, 0xa3, 0x0c);
/// The planned-ramp line. Chosen by validation, not by eye: it has to sit
/// apart from the two lines already in the temperature chart (measured
/// temperature in BLUE, setpoint in MUTED) for every kind of color vision.
///
/// Violet is the only one of the palette's hues that clears the separation
/// checks against BLUE on *both* surfaces the app is drawn on — the light
/// one this palette was written for and the dark one macOS gives it — and
/// on the dark surface it is this same (light-surface) step that separates
/// best: the palette's dark violet step comes out within ΔE 10–13 of the
/// blue, too close to tell the lines apart. What this step loses on dark is
/// contrast against the background (2.2:1), which is why the plan is always
/// named as well as drawn: in the legend and in the live panel. The line is
/// dashed too, so it never relies on hue alone.
pub const VIOLET: egui::Color32 = egui::Color32::from_rgb(0x4a, 0x3a, 0xa7);

/// Plain Return pressed this frame — the dialog-confirm counterpart to
/// Esc-cancel. Unmodified only, so ⌘Return in the schedule editor keeps
/// meaning "run" even while a dialog is open.
pub(crate) fn return_pressed(ui: &mut egui::Ui) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.is_none())
}

/// Which native file dialog is in flight, so `drain_dialog` knows what
/// to do with the answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DialogPurpose {
    /// the connect flow's "where should this session's CSV live?"
    ConnectLogFolder,
    /// the top-bar "folder…" (log folder for the NEXT session)
    ChangeLogFolder,
    /// schedule editor "load…"
    LoadSchedule,
    /// schedule editor "save…"
    SaveSchedule,
}

type DialogRx = Receiver<(DialogPurpose, Option<PathBuf>)>;

/// One point of chart history.
pub struct Sample {
    pub t_min: f64,
    pub t_a: Option<f64>,
    pub setpoint: Option<f64>,
    pub power: Option<f64>,
    /// what the ramp under way planned for this moment (see `crate::ramp`)
    pub planned: Option<f64>,
}

#[derive(Default)]
pub enum LinkState {
    #[default]
    Off,
    /// worker is alive but there is no link; it keeps retrying. Carries
    /// why once an attempt has failed, so the app can say it.
    Connecting { reason: Option<LinkError> },
    /// the instrument answered *IDN? (a bare TCP accept never gets here)
    On { idn: String },
}

/// Handle to the running device worker.
pub struct Link {
    pub req_tx: Sender<Request>,
    pub ev_rx: Receiver<DeviceEvent>,
}

pub struct CryoApp {
    // connection
    pub host: String,
    pub port: String, // kept as text for the edit field
    pub link: Option<Link>,
    pub link_state: LinkState,
    /// Have we EVER reached the instrument this app run? The "connection
    /// lost" banner must only appear for a genuine loss — not flash in
    /// and out during a normal first connect (it inserts between the top
    /// bar and the panels, shoving the layout around).
    pub ever_connected: bool,
    /// The last reason the worker reported for having no link. A failing
    /// connect repeats every few seconds; the console is told once per
    /// *distinct* reason, not once per attempt.
    pub last_link_error: Option<LinkError>,

    // live data
    pub snap: Snapshot,
    pub history: Vec<Sample>,
    /// Where the charts' time axis starts. A reading's x is its own time
    /// minus this — never the moment it happens to be drawn (a held-up UI
    /// used to stack a whole backlog of readings on one spot).
    pub t0: SystemTime,
    /// The ramp the app last commanded: what the planned line and the
    /// "behind by" readout are computed from.
    pub ramp: Option<PlannedRamp>,
    /// "link x-axes": both charts always show the same time range.
    pub link_x: bool,
    /// Held while connected; keeps macOS from putting the app to "App Nap"
    /// (see `platform.rs`).
    pub awake: Option<Awake>,

    // logging
    pub logging_enabled: bool,
    pub log_dir: PathBuf,
    pub csv: Option<CsvLog>,
    /// Native file dialog in flight (non-blocking sheet; see
    /// [`CryoApp::open_dialog`]).
    pub dialog: Option<(DialogPurpose, DialogRx)>,

    // schedule
    pub schedule_text: String,
    pub runner: Option<schedule::RunnerHandle>,
    pub prog_rx: Option<Receiver<Progress>>,
    pub console: Vec<String>,

    /// A ramp-scale measurement in flight (see `rate_gate.rs`).
    pub measuring: Option<Measurement>,
    /// How far the instrument's ramp really moves per K/min commanded
    /// (0.84 on this unit). Commanded rates are divided by it, so that
    /// ramps move at the rate that was written. Remembered between launches.
    pub ramp_scale: f64,
    /// the value as last written to the settings file
    pub saved_ramp_scale: f64,

    // safety
    pub max_setpoint: f64,
    pub jump_confirm_k: f64,
    /// A set command going through confirmation. Two stages, in order:
    /// first decide what happens to a running schedule, then (only if the
    /// jump is big) confirm the jump itself.
    pub pending_set: Option<PendingSet>,
    /// STOP ALL / disconnect finalizes the log; polls must not silently
    /// open a fresh file afterwards.
    pub log_finalized: bool,
    /// Loop control state as last commanded *by this app* (None = unknown,
    /// e.g. right after connecting). The instrument has no safe query for
    /// it, so we track our own commands; after `STOP` setpoints are stored
    /// but nothing heats until `CONTROL` re-engages the loops.
    pub control_on: Option<bool>,

    // manual set controls
    pub manual_setpoint: String,
    pub manual_type: usize, // index into TYPES

    // quick ramp panels (left pane, under 'set setpoint')
    pub quick_target_time: String,
    pub quick_time_min: String,
    pub quick_target_rate: String,
    pub quick_rate: String,
}

pub const TYPES: [&str; 7] = ["PID", "RampP", "RampT", "Man", "Off", "Table", "SCALE"];

/// Staged confirmation for a manual set (see `CryoApp::pending_set`).
#[derive(Clone, Debug)]
pub enum PendingSet {
    /// a schedule is running: decide its fate first
    ScheduleChoice { loop_n: u8, value: f64, typ: Option<String> },
    /// big jump: confirm it (carrying the schedule decision, if any)
    JumpConfirm { loop_n: u8, value: f64, typ: Option<String>, abort_schedule: bool },
}

impl CryoApp {
    pub fn new() -> Self {
        let settings = Settings::load();
        Self {
            host: "192.168.1.5".into(),
            port: "5000".into(),
            link: None,
            link_state: LinkState::Off,
            ever_connected: false,
            last_link_error: None,
            snap: Snapshot::default(),
            history: Vec::new(),
            t0: SystemTime::now(),
            ramp: None,
            link_x: false,
            awake: None,
            logging_enabled: true,
            log_dir: dirs_documents().join("cryocon_logs"),
            csv: None,
            dialog: None,
            schedule_text: schedule::TEMPLATE.into(),
            runner: None,
            prog_rx: None,
            console: vec!["welcome — connect to the instrument or the mock".into()],
            measuring: None,
            ramp_scale: settings.ramp_scale,
            saved_ramp_scale: settings.ramp_scale,
            // a guard against typos (3400 for 340), not a working limit:
            // the experiments here run to 340 K. It used to be 300 — the
            // instrument's over-temperature threshold — which only made
            // sense while that disconnect was switched on. It isn't, so
            // this clamp is the only limit above room temperature.
            max_setpoint: 350.0,
            jump_confirm_k: 10.0,
            pending_set: None,
            log_finalized: false,
            control_on: None,
            manual_setpoint: "298".into(),
            manual_type: 0,
            quick_target_time: "298".into(),
            quick_time_min: "30".into(),
            quick_target_rate: "298".into(),
            quick_rate: "6".into(),
        }
    }

    fn console_push(&mut self, line: String) {
        self.console.push(line);
        let cap = 400;
        if self.console.len() > cap {
            self.console.drain(..self.console.len() - cap);
        }
    }

    /// Fire one request at the worker and wait briefly for its reply.
    fn ask(&self, cmd: DeviceCmd) -> Option<crate::device::DeviceReply> {
        let link = self.link.as_ref()?;
        let (tx, rx) = std::sync::mpsc::channel();
        link.req_tx
            .send(Request { cmd, reply: tx })
            .ok()?;
        rx.recv_timeout(std::time::Duration::from_secs(3)).ok()
    }

    fn connect(&mut self) {
        // validate the port up front so a typo fails fast, before the
        // native sheet even opens
        if let Err(_) = self.port.parse::<u16>() {
            self.console_push("ERROR: port is not a number".into());
            return;
        }
        // Ask where this session's log should live — every session, so the
        // choice can never be a forgotten stale default. Non-blocking:
        // `finish_connect` runs when the sheet answers (see drain_dialog).
        if self.logging_enabled {
            self.open_dialog(DialogPurpose::ConnectLogFolder);
            return;
        }
        self.finish_connect();
    }

    fn finish_connect(&mut self) {
        let port: u16 = match self.port.parse() {
            Ok(p) => p,
            Err(_) => {
                self.console_push("ERROR: port is not a number".into());
                return;
            }
        };
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        Worker::spawn(self.host.clone(), port, req_rx, ev_tx);
        self.link = Some(Link { req_tx, ev_rx });
        self.link_state = LinkState::Connecting { reason: None };
        self.last_link_error = None;
        self.history.clear();
        self.t0 = SystemTime::now();
        self.ramp = None;
        // sampling, logging and the display all depend on this app's
        // timers firing; do not let macOS throttle them while connected
        self.awake = Some(Awake::acquire(
            "cryocon-gui is sampling the temperature controller",
        ));
        self.log_finalized = false; // new session, new log allowed
        self.control_on = None; // unknown until we command it
        self.console_push(format!("connecting to {}:{} ...", self.host, port));
    }

    /// Open a native file dialog WITHOUT blocking the UI thread. The old
    /// blocking dialogs froze the app mid-frame and left the main window
    /// with a jarring twitch when macOS handed control back; rfd's async
    /// API shows a proper attached sheet instead, the app loop keeps
    /// running, and the answer arrives on a channel (`drain_dialog`
    /// applies it).
    fn open_dialog(&mut self, purpose: DialogPurpose) {
        if self.dialog.is_some() {
            return; // one dialog at a time
        }
        let (tx, rx) = std::sync::mpsc::channel();
        match purpose {
            DialogPurpose::ConnectLogFolder | DialogPurpose::ChangeLogFolder => {
                let title = match purpose {
                    // one asks where THIS session's log goes, the other
                    // where the next one will
                    DialogPurpose::ConnectLogFolder => "folder for the session's CSV log",
                    _ => "log folder for the NEXT session",
                };
                let fut = rfd::AsyncFileDialog::new()
                    .set_title(title)
                    .set_directory(self.log_dir.clone())
                    .pick_folder();
                wait_dialog(purpose, fut, tx);
            }
            DialogPurpose::LoadSchedule => {
                let fut = rfd::AsyncFileDialog::new()
                    .add_filter("schedule", &["txt"])
                    .pick_file();
                wait_dialog(purpose, fut, tx);
            }
            DialogPurpose::SaveSchedule => {
                let fut = rfd::AsyncFileDialog::new()
                    .set_file_name("schedule.txt")
                    .save_file();
                wait_dialog(purpose, fut, tx);
            }
        }
        self.dialog = Some((purpose, rx));
    }

    /// Apply a native dialog's answer once it arrives.
    fn drain_dialog(&mut self) {
        let msg = match &self.dialog {
            Some((_, rx)) => rx.try_recv().ok(),
            None => return,
        };
        let (purpose, path) = match msg {
            Some(m) => m,
            None => return, // still open
        };
        self.dialog = None;
        match purpose {
            DialogPurpose::ConnectLogFolder => {
                match path {
                    Some(dir) => {
                        self.log_dir = dir;
                        self.csv = None; // a fresh file is created in that folder
                        self.console_push(format!(
                            "log folder for this session: {}",
                            self.log_dir.display()
                        ));
                    }
                    None => {
                        self.logging_enabled = false;
                        self.console_push(
                            "no folder chosen — CSV logging is OFF for this session \
                             (re-enable via the checkbox + folder… button)"
                                .into(),
                        );
                    }
                }
                self.finish_connect();
            }
            DialogPurpose::ChangeLogFolder => {
                if let Some(dir) = path {
                    self.log_dir = dir;
                    match &self.csv {
                        Some(_open_log) => self.console_push(format!(
                            "next session logs to {} (current file keeps going)",
                            self.log_dir.display()
                        )),
                        None => self.console_push(format!(
                            "log folder set: {}",
                            self.log_dir.display()
                        )),
                    }
                }
            }
            DialogPurpose::LoadSchedule => {
                if let Some(p) = path {
                    match std::fs::read_to_string(&p) {
                        Ok(text) => self.schedule_text = text,
                        Err(e) => self.console_push(format!("ERROR: {e}")),
                    }
                }
            }
            DialogPurpose::SaveSchedule => {
                if let Some(p) = path {
                    let _ = std::fs::write(&p, &self.schedule_text);
                }
            }
        }
    }

    /// Engage or disengage loop control (the instrument's CONTROL / STOP).
    /// A stored setpoint only heats once control is ON.
    pub fn set_control(&mut self, on: bool) {
        let event = if on { "control on" } else { "control off" };
        let reply = self.ask(if on { DeviceCmd::Control } else { DeviceCmd::Stop });
        // the reason matters and is never swallowed: "rejected" is the
        // instrument refusing, anything else is the link — say which
        let ok = match &reply {
            Some(DeviceReply::Ok) => true,
            Some(DeviceReply::Nak(e)) => {
                self.console_push(format!("ERROR: {event}: {e}"));
                false
            }
            Some(DeviceReply::Error(e)) => {
                self.console_push(format!("ERROR: {event} failed: {e}"));
                false
            }
            Some(other) => {
                self.console_push(format!("ERROR: {event}: unexpected reply {other:?}"));
                false
            }
            None => {
                self.console_push(format!(
                    "ERROR: {event}: no reply from the device worker"
                ));
                false
            }
        };
        self.control_on = Some(on).filter(|_| ok);
        if ok {
            self.console_push(event.to_string());
            self.csv_row(&event);
            if !on {
                self.ramp = None; // nothing is following the plan any more
            }
            // turning control on with a far-away stored setpoint means
            // "drive there NOW" — say so before the chart does
            if on {
                if let (Some(t), Some(sp)) = (self.snap.t_a, self.snap.setpoint_1) {
                    if (t - sp).abs() > 5.0 {
                        self.console_push(format!(
                            "note: driving toward the stored setpoint {sp:.1} K \
                             ({:+.1} K from {t:.1} K)",
                            sp - t
                        ));
                    }
                }
            }
        }
    }

    /// Change the ramp scale and remember it. A value outside the
    /// plausible range is pulled back to the edge of it, not trusted.
    pub fn set_ramp_scale(&mut self, v: f64) {
        self.ramp_scale = v.clamp(
            crate::settings::RAMP_SCALE_RANGE.0,
            crate::settings::RAMP_SCALE_RANGE.1,
        );
        if (self.ramp_scale - self.saved_ramp_scale).abs() <= 1e-4 {
            return;
        }
        let settings = Settings { ramp_scale: self.ramp_scale };
        match settings.save() {
            Ok(()) => self.saved_ramp_scale = self.ramp_scale,
            Err(e) => {
                let where_to = Settings::path().map(|p| p.display().to_string()).unwrap_or_default();
                self.console_push(format!("ERROR: cannot save the settings ({where_to}): {e}"));
            }
        }
    }

    /// The one big red button: heaters off, schedule aborted, log closed.
    /// Reports exactly which of those actually happened.
    fn stop_all(&mut self) {
        let mut parts: Vec<String> = Vec::new();
        if let Some(r) = &self.runner {
            r.abort.store(true, std::sync::atomic::Ordering::Relaxed);
            parts.push("schedule aborted".into());
        }
        // an in-flight measurement leg is also a thing that heats
        if let Some(m) = &self.measuring {
            m.abort.store(true, std::sync::atomic::Ordering::Relaxed);
            parts.push("ramp-scale measurement aborted".into());
        }
        // the leg thread never STOPs by itself, and this function sends
        // its own STOP below — so closing its window is all it takes
        self.measuring = None;
        self.ramp = None; // whatever was planned, this stops it
        // "heaters stopped" is only true once the instrument has taken the
        // STOP — an unconfirmed one must be the loudest line of the report
        let mut heaters_stopped = false;
        if self.link.is_some() {
            match self.ask(DeviceCmd::Stop) {
                Some(DeviceReply::Ok) => {
                    heaters_stopped = true;
                    parts.push("heaters stopped".into());
                }
                Some(DeviceReply::Nak(e)) => {
                    parts.push(format!("ERROR: STOP rejected by the instrument: {e}"));
                }
                Some(DeviceReply::Error(e)) => {
                    parts.push(format!("ERROR: STOP not confirmed — {e}"));
                }
                Some(_) => parts.push("ERROR: STOP — unexpected reply".into()),
                None => parts.push("ERROR: STOP — no reply from the device worker".into()),
            }
        }
        if let Some(csv) = self.csv.take() {
            // `take()` drops (and closes) the file when this binding dies
            self.console_push(format!("log closed: {}", csv.path.display()));
            self.log_finalized = true; // polls must not open a fresh file
            parts.push("log closed".into());
        }
        if parts.is_empty() {
            self.console_push("STOP ALL — nothing was running".into());
        } else {
            self.console_push(format!("STOP ALL — {}", parts.join(", ")));
        }
        self.control_on = if heaters_stopped { Some(false) } else { None };
        if heaters_stopped {
            self.console_push(
                "loops are now OFF: setpoints are stored but will not heat \
                 until 'control on' (left panel) or a schedule 'control' step"
                    .into(),
            );
        } else if self.link.is_some() {
            self.console_push(
                "WARNING: loop state unknown — check the instrument's front panel"
                    .into(),
            );
        }
    }

    fn disconnect(&mut self) {
        if let Some(link) = self.link.take() {
            // best-effort shutdown; the worker exits on receiving this
            let (tx, _rx) = std::sync::mpsc::channel();
            let _ = link.req_tx.send(Request { cmd: DeviceCmd::Shutdown, reply: tx });
        }
        self.csv = None; // close the log file with the session
        self.link_state = LinkState::Off;
        self.ever_connected = false;
        self.last_link_error = None;
        self.ramp = None;
        self.awake = None; // nothing left to stay awake for
        self.console_push("disconnected".into());
    }

    /// Is the jump from the current setpoint big enough to need a confirm?
    fn needs_jump_confirm(&self, value: f64) -> bool {
        self.snap
            .setpoint_1
            .map(|cur| (cur - value).abs() > self.jump_confirm_k)
            .unwrap_or(true)
    }

    /// Send a setpoint change through the safety checks.
    /// Unconfirmed sets land in a staged dialog instead (see `PendingSet`):
    /// schedule decision first, jump confirmation second.
    pub fn do_set(&mut self, loop_n: u8, value: f64, typ: Option<String>, confirmed: bool) {
        let clamped = if value > self.max_setpoint {
            self.console_push(format!(
                "WARNING: {value} clamped to max setpoint {}",
                self.max_setpoint
            ));
            self.max_setpoint
        } else {
            value
        };
        if !confirmed {
            if self.runner.is_some() {
                // stage 1: what happens to the running schedule?
                self.pending_set = Some(PendingSet::ScheduleChoice {
                    loop_n,
                    value: clamped,
                    typ,
                });
                return;
            }
            if self.needs_jump_confirm(clamped) {
                // no schedule involved: straight to the jump confirm
                self.pending_set = Some(PendingSet::JumpConfirm {
                    loop_n,
                    value: clamped,
                    typ,
                    abort_schedule: false,
                });
                return;
            }
        }
        if let Some(t) = &typ {
            let _ = self.ask(DeviceCmd::SetLoopType { loop_n, typ: t.clone() });
        }
        if self.control_on != Some(true) {
            self.console_push(
                "note: loops are OFF — setpoint stored, but nothing heats \
                 until 'control on'"
                    .into(),
            );
        }
        match self.ask(DeviceCmd::SetSetpoint { loop_n, value: clamped }) {
            Some(crate::device::DeviceReply::Ok) => {
                let event = match &typ {
                    Some(t) => format!("set loop{loop_n} -> {clamped} ({t})"),
                    None => format!("set loop{loop_n} -> {clamped}"),
                };
                self.console_push(event.clone());
                self.csv_row(&event);
                // a ramping set starts a new plan; any other set ends the
                // old one (a plain setpoint has no trajectory to show)
                self.ramp = None;
                // the loop's stored rate is polled every cycle
                if loop_n == 1
                    && typ.as_deref().is_some_and(is_ramp_type)
                    && let (Some(t_from), Some(rate)) =
                        (self.snap.t_a, self.snap.rate_1.filter(|r| *r > 0.0))
                {
                    self.ramp = Some(PlannedRamp::new(
                        t_from,
                        SystemTime::now(),
                        clamped,
                        rate,
                    ));
                }
            }
            Some(crate::device::DeviceReply::Nak(e))
            | Some(crate::device::DeviceReply::Error(e)) => {
                self.console_push(format!("ERROR: setpoint rejected: {e}"));
            }
            None => self.console_push("ERROR: no device connection".into()),
            Some(_) => {} // Snapshot/Text never answer a set command
        }
    }

    /// Write one CSV row (if logging is on), using the latest snapshot.
    /// After STOP ALL / disconnect the session's log is final — a new one
    /// is only started by the next connect, never by a background poll.
    /// End-of-day warm-up: one press — control on (if off), heat to
    /// 298 K at full heater power, then hold. Skips the rate-calibration
    /// gate on purpose: the exact rate does not matter, and the button
    /// must work friction-free right after a STOP ALL (control off).
    /// Run through the same runner as everything else, so abort, console
    /// and CSV behave identically. The setpoint holds 298 K while
    /// samples are taken out; STOP ALL closes the day.
    pub fn start_warmup(&mut self) {
        if self.runner.is_some() {
            self.console_push(
                "ERROR: a schedule is already running — abort it first".into(),
            );
            return;
        }
        if self.measuring.is_some() {
            self.console_push(
                "ERROR: a ramp-scale measurement is running — cancel it first".into(),
            );
            return;
        }
        if self.link.is_none() {
            self.console_push("ERROR: not connected".into());
            return;
        }
        if self.control_on != Some(true) {
            self.console_push("warm-up: engaging control".into());
        }
        self.console_push(
            "warm-up: heating to 298 K at full heater power, then hold — \
             expect roughly 15-20 min from ~100 K; press STOP ALL once \
             the samples are out"
                .into(),
        );
        // Rate 100 K/min commanded (the instrument accepts it): the glide
        // runs far ahead of the plant, so the heater pegs at 100% — the
        // physically fastest warm-up — and the loop still lands smoothly
        // in closed loop at 298 (same end behavior as any RampP arrival).
        // Verified on this unit 2026-09-30: sustained 100% heater, no
        // fault, at commanded rate 100.
        // The nominal rate is a request for full power, not a trajectory
        // anything could keep — so the warm-up reports no plan (there
        // would be nothing meaningful to draw).
        let steps = vec![
            Step::Control,
            Step::Rate { loop_n: 1, value_k_per_min: 100.0 },
            Step::Set { loop_n: 1, value: 298.0, typ: Some("RampP".into()) },
            Step::Stable { loop_n: 1, tol_k: 2.0, timeout_s: 3600 },
        ];
        self.start_steps(steps, Vec::new(), false);
    }

    /// "new session" in the charts: rotate the log and start the charts
    /// afresh, without touching the instrument — for several experiments
    /// in one connection, each with a dedicated log. The old file ends
    /// with a pointer row; a fresh timestamped file opens in the same
    /// folder with a marker row. This also re-arms logging after STOP ALL
    /// (which finalizes the log until reconnect).
    pub fn new_session(&mut self) {
        let had_log = self.csv.is_some();
        if had_log {
            self.csv_row("new session — log ends here");
        }
        self.csv = None; // close (and thus flush) the old file
        self.log_finalized = false; // deliberate: a fresh file is wanted
        self.history.clear();
        self.t0 = SystemTime::now();
        // the instrument keeps following the same ramp, so the planned
        // line simply continues in the empty chart
        self.csv_row("new session"); // creates the fresh file with a marker
        let msg = match (&self.csv, had_log) {
            (Some(new), true) => format!(
                "new session: charts cleared — log rotated, now logging to {}",
                new.path.display()
            ),
            (Some(new), false) => format!(
                "new session: charts cleared — logging to {}",
                new.path.display()
            ),
            (None, _) => "new session: charts cleared (CSV logging is off)".into(),
        };
        self.console_push(msg);
    }

    /// Write one CSV row for something the app just did (if logging is on).
    /// After STOP ALL / disconnect the session's log is final — a new one
    /// is only started by the next connect, never by a background poll.
    pub fn csv_row(&mut self, event: &str) {
        if self.log_ready()
            && let Some(log) = self.csv.as_mut()
        {
            log.event(event, &self.snap);
        }
    }

    /// Write one CSV row for a reading, stamped with the reading's own
    /// time (see `CsvLog::sample`).
    fn csv_sample(&mut self, event: &str, s: &Snapshot) {
        if self.log_ready()
            && let Some(log) = self.csv.as_mut()
        {
            log.sample(event, s);
        }
    }

    /// Is logging on, with a file open for this session? Opens one if
    /// needed. Returns false when the session's log is final.
    fn log_ready(&mut self) -> bool {
        if !self.logging_enabled || self.log_finalized {
            return false;
        }
        if self.csv.is_none() {
            match CsvLog::create(&self.log_dir) {
                Ok(log) => {
                    self.console_push(format!("logging to {}", log.path.display()));
                    self.csv = Some(log);
                }
                Err(e) => {
                    self.console_push(format!("ERROR: cannot open CSV log: {e}"));
                    return false;
                }
            }
        }
        true
    }

    fn drain_events(&mut self) {
        // NB: receive into an owned value *before* touching `self`, so the
        // borrow of the channel ends each iteration (a first Rust lesson:
        // the borrow checker forbids holding a borrow across a mutation).
        loop {
            let ev = match self.link.as_ref() {
                Some(link) => link.ev_rx.try_recv(),
                None => return,
            };
            match ev {
                Ok(DeviceEvent::Connected(idn)) => {
                    self.link_state = LinkState::On { idn: idn.clone() };
                    self.ever_connected = true;
                    self.console_push(format!("connected: {idn}"));
                    // provenance row: a log should record where it came
                    // from. The mock imitates the real IDN down to the
                    // serial, so host:port is the decisive part. Commas
                    // would shift the CSV columns — hence the replace.
                    let event = format!(
                        "connected {}:{} {}",
                        self.host,
                        self.port,
                        idn.replace(',', " ")
                    );
                    self.csv_row(&event);
                }
                Ok(DeviceEvent::Disconnected(reason)) => {
                    self.ramp = None; // without a link, nobody knows what it follows
                    let was_on = matches!(self.link_state, LinkState::On { .. });
                    let is_new = self.last_link_error.as_ref() != Some(&reason);
                    self.link_state = LinkState::Connecting {
                        reason: Some(reason.clone()),
                    };
                    // a dropped link is always news. A first connect that
                    // keeps failing repeats every few seconds — say it
                    // once per distinct reason, not once per attempt
                    if was_on {
                        self.console_push(format!(
                            "CONNECTION LOST: {} — retrying",
                            reason.message()
                        ));
                        self.console_push(
                            "the instrument's state is unknown: check its front \
                             panel before touching the heaters"
                                .into(),
                        );
                        // the log must show the gap: polls stop here and a
                        // fresh 'connected' row marks the return
                        self.csv_row(&format!("connection lost: {}", reason.tag()));
                    } else if is_new {
                        self.console_push(format!(
                            "NOT CONNECTED: {}",
                            reason.message()
                        ));
                        self.console_push(
                            "(the app keeps retrying every few seconds; nothing is \
                             under app control until it says connected)"
                                .into(),
                        );
                    }
                    self.last_link_error = Some(reason);
                }
                Ok(DeviceEvent::Snapshot(s)) => {
                    // the instrument's own CONTROL? answer wins over our
                    // bookkeeping whenever the firmware provides one
                    if let Some(on) = s.control_on {
                        self.control_on = Some(on);
                    }
                    // the plan is only real while the instrument is still
                    // under control and still heading for its target: a
                    // setpoint changed elsewhere (front panel, web page)
                    // means nobody is following it
                    if let Some(ramp) = self.ramp
                        && (!ramp.matches_setpoint(s.setpoint_1) || s.control_on == Some(false))
                    {
                        self.console_push(format!(
                            "planned ramp dropped — the instrument is no longer \
                             heading for {} K under control",
                            ramp.target
                        ));
                        self.ramp = None;
                    }
                    let planned = self.ramp.map(|r| r.planned(s.at));
                    self.snap = s.clone();
                    let t_min = s
                        .at
                        .duration_since(self.t0)
                        .map(|d| d.as_secs_f64() / 60.0)
                        .unwrap_or(0.0); // from before this chart started
                    self.history.push(Sample {
                        t_min,
                        t_a: s.t_a,
                        setpoint: s.setpoint_1,
                        power: s.power_1,
                        planned,
                    });
                    // keep the last ~6 h at one reading per second
                    if self.history.len() > 21_600 {
                        self.history.drain(..self.history.len() - 21_600);
                    }
                    let event = format!(
                        "poll loop1 T={} sp={}",
                        s.t_a.map(|v| format!("{v:.3}")).unwrap_or_else(|| "?".into()),
                        s.setpoint_1
                            .map(|v| format!("{v:.3}"))
                            .unwrap_or_else(|| "?".into()),
                    );
                    let power = s
                        .power_1
                        .map(|p| format!(" P={p:.0}%"))
                        .unwrap_or_default();
                    self.csv_sample(&(event + &power), &s);
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => return,
            }
        }
    }

    fn drain_progress(&mut self) {
        loop {
            let msg = match self.prog_rx.as_ref() {
                Some(rx) => rx.try_recv(),
                None => return,
            };
            match msg {
                Ok(Progress::Line(line)) => {
                    // step headers ("[2/5] set loop1 -> 299") also go to CSV
                    if line.starts_with('[') {
                        if let Some(event) = line.split("] ").nth(1) {
                            // keep our view of the control state in sync with
                            // what the schedule commanded
                            match event {
                                "control ON" => self.control_on = Some(true),
                                "control STOP" => self.control_on = Some(false),
                                _ => {}
                            }
                            self.csv_row(event);
                        }
                    }
                    self.console_push(line);
                }
                Ok(Progress::Ramp { at, t_from, target, rate_k_per_min }) => {
                    // a schedule or quick ramp has started a ramp: from
                    // here on the charts carry its ideal trajectory
                    self.ramp = Some(PlannedRamp::new(t_from, at, target, rate_k_per_min));
                    let note = format!(
                        "planned ramp: {t_from:.1} -> {target} K at {rate_k_per_min:.3} K/min \
                         ({} min)",
                        (target - t_from).abs() / rate_k_per_min
                    );
                    self.console_push(note.clone());
                    self.csv_row(&note);
                }
                Ok(Progress::Finished(ok)) => {
                    self.console_push(if ok {
                        "schedule complete".into()
                    } else {
                        "schedule stopped".into()
                    });
                    self.runner = None;
                    self.prog_rx = None;
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => return,
            }
        }
    }
}

fn dirs_documents() -> PathBuf {
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join("Documents"))
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Park a dialog future on a helper thread; the answer (path, or None if
/// cancelled) is sent back for `drain_dialog`. `pollster` is a minimal
/// executor — enough for one future, no async runtime in the app.
fn wait_dialog(
    purpose: DialogPurpose,
    fut: impl std::future::Future<Output = Option<rfd::FileHandle>> + Send + 'static,
    tx: std::sync::mpsc::Sender<(DialogPurpose, Option<PathBuf>)>,
) {
    std::thread::spawn(move || {
        let result = pollster::block_on(fut).map(|h| h.path().to_path_buf());
        let _ = tx.send((purpose, result));
    });
}

impl eframe::App for CryoApp {
    // Called by eframe while the event loop is still alive, right before
    // the window/renderer teardown. On this macOS version that teardown
    // aborts inside AppKit (an NSTouchBar display-flush observer throws
    // after the window closes — see the crash reports), which macOS then
    // reports as "quit unexpectedly". Exiting here, before any of that
    // runs, is a clean quit: nothing is lost (CSV rows are flushed as
    // they are written) and the heaters' state is the instrument's own.
    fn on_exit(&mut self) {
        // stop anything this app is driving, then leave without handing
        // control back to the crashing teardown
        if let Some(r) = &self.runner {
            r.abort.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(m) = &self.measuring {
            m.abort.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.csv = None; // close + flush the session log
        std::process::exit(0);
    }

    // eframe 0.36 hands the app a root Ui instead of a bare Context
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_events();
        self.drain_progress();
        self.drain_dialog();

        self.top_bar(ui);
        self.banner(ui);
        // egui 0.36 merged Side/TopBottom panels into one `Panel` type.
        // Four regions, three drag handles:
        //   left   — live panel (its right edge is draggable, as before)
        //   top    — charts   (resizable: handle on its bottom edge)
        //   middle — schedule (fills whatever the neighbours leave it)
        //   bottom — console  (resizable: handle on its top edge)
        // so both boundaries around the schedule drag exactly like the
        // live panel's divider.
        egui::Panel::left("live")
            .default_size(300.0)
            .min_size(220.0)
            // The panel's content is taller than the default window: a
            // smaller window, or a ramp under way, used to push the safety
            // settings and the warm-up button off the bottom, where nothing
            // could reach them. It scrolls instead. The scroll bar is the
            // thin, always-visible kind: egui's default bar is invisible
            // unless the pointer is already over the area, and nothing then
            // said that the panel continues below the window edge.
            .show(ui, |ui| {
                ui.style_mut().spacing.scroll = egui::style::ScrollStyle::thin();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.live_panel(ui));
            });
        egui::Panel::top("charts")
            .resizable(true) // side panels default to resizable; top/bottom don't
            // defaults sized so the schedule has a strip of its own in the
            // 1200x800 default window: ~40 (top bar) + 365 + 170 ≈ 575,
            // leaving ~225 for the schedule
            .default_size(365.0)
            .min_size(320.0)
            .show(ui, |ui| self.charts(ui));
        egui::Panel::bottom("console")
            .resizable(true)
            .default_size(170.0)
            .min_size(90.0)
            .show(ui, |ui| self.console_panel(ui));
        // the schedule keeps the middle strip: the editor fills it and
        // scrolls internally; validation + buttons pin to its bottom edge
        // (laid out inside schedule_ui.rs)
        egui::CentralPanel::default().show(ui, |ui| {
            self.schedule_section(ui);
        });

        // keep the UI fresh while anything is running
        if self.link.is_some() || self.runner.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }

        // staged confirmation: schedule decision FIRST, jump confirm second
        match self.pending_set.clone() {
            Some(PendingSet::ScheduleChoice { loop_n, value, typ }) => {
                egui::Window::new("a schedule is running")
                    .collapsible(false)
                    .resizable(false)
                    .show(&ctx, |ui| {
                        // Esc = cancel, same as the button; Return =
                        // the primary action, "apply — schedule continues"
                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.pending_set = None;
                        }
                        let mut proceed = return_pressed(ui);
                        ui.label(format!(
                            "manual setpoint: {} K{}",
                            value,
                            // as_deref(): borrow the String, keep `typ` usable below
                            typ.as_deref()
                                .map(|t| format!("  (type {t})"))
                                .unwrap_or_default()
                        ));
                        ui.label(
                            egui::RichText::new(
                                "the schedule's next step would take the setpoint back",
                            )
                            .small()
                            .color(INK2),
                        );
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("apply — schedule continues").clicked() {
                                proceed = true;
                            }
                            if ui
                                .button(egui::RichText::new("apply & abort schedule").color(RED))
                                .clicked()
                            {
                                self.pending_set = if self.needs_jump_confirm(value) {
                                    Some(PendingSet::JumpConfirm {
                                        loop_n,
                                        value,
                                        typ: typ.clone(),
                                        abort_schedule: true,
                                    })
                                } else {
                                    if let Some(r) = &self.runner {
                                        r.abort
                                            .store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    self.do_set(loop_n, value, typ.clone(), true);
                                    None
                                };
                            }
                            if ui.button("cancel").clicked() {
                                self.pending_set = None;
                            }
                        });
                        // shared branch for the button and Return
                        if proceed {
                            self.pending_set = if self.needs_jump_confirm(value) {
                                Some(PendingSet::JumpConfirm {
                                    loop_n,
                                    value,
                                    typ: typ.clone(),
                                    abort_schedule: false,
                                })
                            } else {
                                self.do_set(loop_n, value, typ.clone(), true);
                                None
                            };
                        }
                    });
            }
            Some(PendingSet::JumpConfirm { loop_n, value, typ, abort_schedule }) => {
                egui::Window::new("confirm setpoint jump")
                    .collapsible(false)
                    .resizable(false)
                    .show(&ctx, |ui| {
                        // Esc = cancel, same as the button; Return = confirm
                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.pending_set = None;
                        }
                        let confirm = return_pressed(ui);
                        let current = self.snap.setpoint_1;
                        ui.label(format!(
                            "setpoint: {} -> {value} K{}",
                            current.map(|v| format!("{v:.1}")).unwrap_or_else(|| "?".into()),
                            typ.clone()
                                .map(|t| format!("  (type {t})"))
                                .unwrap_or_default(),
                        ));
                        if let Some(cur) = current {
                            ui.label(format!("jump: {:.1} K", (cur - value).abs()));
                        }
                        if abort_schedule {
                            ui.label(
                                egui::RichText::new("the schedule will be aborted too")
                                    .small()
                                    .color(INK2),
                            );
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("confirm").clicked() || confirm {
                                if abort_schedule {
                                    if let Some(r) = &self.runner {
                                        r.abort
                                            .store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                                self.pending_set = None;
                                self.do_set(loop_n, value, typ, true);
                            }
                            if ui.button("cancel").clicked() {
                                self.pending_set = None;
                            }
                        });
                    });
            }
            None => {}
        }

        // the ramp-scale measurement's window (progress + cancel)
        self.measurement_ui(&ctx);
    }
}

// top bar + banner live here (small enough to stay in mod.rs)

impl CryoApp {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top")
            // Fixed height. A center-aligned row inside a height-hugging
            // panel centers against the panel's AVAILABLE height — which
            // here is the whole remaining window — and that fed back
            // frame by frame until the strip filled the app. Bounding the
            // height gives the centering a small, well-defined box (and
            // makes vertical drift impossible).
            .exact_size(44.0)
            .show(ui, |ui| {
                // centered row; not plain `ui.horizontal()` — since egui
                // 0.36 that top-aligns its content
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let linked = self.link.is_some();
                ui.label("host");
                ui.text_edit_singleline(&mut self.host).on_hover_text(
                    "instrument address; use 127.0.0.1 with the mock's port",
                );
                ui.label("port");
                ui.text_edit_singleline(&mut self.port);
                if ui
                    .small_button("mock")
                    .on_hover_text("offline simulator preset (run mock_cryocon.py first)")
                    .clicked()
                {
                    self.host = "127.0.0.1".into();
                    self.port = "15000".into();
                }
                if linked {
                    if ui.button("disconnect").clicked() {
                        self.disconnect();
                    }
                } else {
                    // a sheet is up: don't let a second connect start
                    ui.add_enabled_ui(self.dialog.is_none(), |ui| {
                        if ui.button("connect").clicked() {
                            self.connect();
                        }
                    });
                }
                // status lamp. While there is no link, the bar says so in
                // words — a colored dot alone was read as "connected" on
                // 2026-12-04, with nothing on the wire behind it
                let (color, note, tag) = match &self.link_state {
                    LinkState::Off => (MUTED, "off".to_string(), None),
                    LinkState::Connecting { reason } => (
                        ORANGE,
                        reason
                            .as_ref()
                            .map(|r| r.message())
                            .unwrap_or_else(|| "connecting…".to_string()),
                        Some(reason.as_ref().map_or("connecting…", |_| "no link — retrying")),
                    ),
                    LinkState::On { idn } => {
                        (egui::Color32::from_rgb(0x0c, 0xa3, 0x0c), idn.clone(), None)
                    }
                };
                ui.colored_label(color, "●").on_hover_text(note.clone());
                if let Some(tag) = tag {
                    ui.label(egui::RichText::new(tag).small().color(ORANGE))
                        .on_hover_text(note);
                }
                ui.separator();
                ui.checkbox(&mut self.logging_enabled, "CSV log");
                if ui.button("folder…").clicked() {
                    // the non-blocking picker, like every other dialog.
                    // This was the one left on the blocking call: for as
                    // long as it was open the UI thread stood still and
                    // the log did not get a row (a backlog landed at once
                    // when it closed)
                    self.open_dialog(DialogPurpose::ChangeLogFolder);
                }
                ui.label(
                    egui::RichText::new(self.log_dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default())
                        .color(MUTED),
                )
                .on_hover_text(self.log_dir.display().to_string());

                // Same left-to-right flow and vertical alignment as every
                // other element in the bar — no floating right-anchored
                // cell. When the window gets narrow, this clips away like
                // the rest (STOP ALL goes last, after the folder name).
                ui.separator();
                // Quiet by default; loud (filled red) exactly when a
                // schedule is running and stopping actually matters.
                let hot = self.runner.is_some();
                let text = egui::RichText::new("STOP ALL")
                    .color(if hot { egui::Color32::WHITE } else { RED });
                let mut btn = egui::Button::new(text);
                if hot {
                    btn = btn.fill(RED);
                }
                if ui.add_sized([110.0, 28.0], btn).clicked() {
                    self.stop_all();
                }
            });
        });
    }

    fn banner(&mut self, ui: &mut egui::Ui) {
        // Only for a genuine loss: a fresh connect also sits in
        // Connecting for a moment, and flashing the banner then shoves
        // the whole layout down and back (the "twitch").
        let show = matches!(self.link_state, LinkState::Connecting { .. })
            && self.link.is_some()
            && self.ever_connected;
        if !show {
            return;
        }
        let why = match &self.link_state {
            LinkState::Connecting { reason } => reason.as_ref().map(|r| r.message()),
            _ => None,
        };
        egui::Panel::top("banner").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(ORANGE, "⚠");
                ui.label(
                    egui::RichText::new(match &why {
                        Some(reason) => format!("connection lost: {reason}"),
                        None => "connection lost — retrying".to_string(),
                    })
                    .color(INK2),
                );
                if ui.small_button("give up").clicked() {
                    self.disconnect();
                }
            });
        });
    }
}
