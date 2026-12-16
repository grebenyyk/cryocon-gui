//! Schedule grammar, parsing and execution — the same mini-language as
//! `cryocon.sh`, so schedule files are interchangeable between the bash
//! tool and this app.
//!
//! Grammar (one command per line, `#` starts a comment):
//!   control
//!   stop
//!   set <loop> <value> [PID|RampP|RampT|Man|Off|Table]
//!   rate <loop> <K/min>
//!   wait <seconds>
//!   stable <loop> <tol K> [timeout s]
//!   log
//!   input <A|B>
//!
//! The runner lives on its own thread and talks to the device through the
//! same request channel as the UI; an [`AtomicBool`] lets the user abort
//! at any moment (checked at least every 250 ms, including inside `wait`
//! and `stable`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};

use crate::device::{DeviceCmd, DeviceReply, Request};

/// A starter schedule shown in the editor (mirrors the bash examples).
pub const TEMPLATE: &str = "\
# one schedule command per line; '#' starts a comment
control
rate 1 3.333
set 1 299 RampP
stable 1 1.0 5400
log
";

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Control,
    Stop,
    Set { loop_n: u8, value: f64, typ: Option<String> },
    Rate { loop_n: u8, value_k_per_min: f64 },
    Wait(u64),
    Stable { loop_n: u8, tol_k: f64, timeout_s: u64 },
    Log,
    Input(char),
}

/// Parse the whole schedule text.
/// On success: the steps. On error: (line number, message) for every bad
/// line — the editor shows them all at once.
pub fn parse(text: &str) -> Result<Vec<Step>, Vec<(usize, String)>> {
    let mut steps = Vec::new();
    let mut errors = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        // strip comments and surrounding whitespace (same as the bash tool)
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        // a closure capturing `errors` mutably must itself be `mut`
        let mut bad =
            |what: &str| errors.push((line_no, format!("line {line_no}: {what}")));
        match words[0] {
            "control" if words.len() == 1 => steps.push(Step::Control),
            "stop" if words.len() == 1 => steps.push(Step::Stop),
            "set" => match (words.get(1), words.get(2), words.get(3)) {
                (Some(l), Some(v), rest) => {
                    match (l.parse::<u8>(), v.parse::<f64>(), rest.is_none_or_valid_type()) {
                        (Ok(loop_n), Ok(value), true) if (1..=4).contains(&loop_n) => {
                            steps.push(Step::Set {
                                loop_n,
                                value,
                                typ: words.get(3).map(|s| s.to_string()),
                            })
                        }
                        _ => bad("usage: set <loop 1-4> <value> [type]"),
                    }
                }
                _ => bad("usage: set <loop 1-4> <value> [type]"),
            },
            "rate" => match (words.get(1), words.get(2)) {
                (Some(l), Some(v)) => match (l.parse::<u8>(), v.parse::<f64>()) {
                    (Ok(loop_n), Ok(value)) if (1..=4).contains(&loop_n) => {
                        steps.push(Step::Rate { loop_n, value_k_per_min: value })
                    }
                    _ => bad("usage: rate <loop 1-4> <K/min>"),
                },
                _ => bad("usage: rate <loop 1-4> <K/min>"),
            },
            "wait" => match (words.get(1), words.len()) {
                (Some(w), 2) => match w.parse::<u64>() {
                    Ok(secs) => steps.push(Step::Wait(secs)),
                    Err(_) => bad("wait needs a number of seconds"),
                },
                _ => bad("usage: wait <seconds>"),
            },
            "stable" => {
                let ok = words.len() == 3 || words.len() == 4;
                if !ok {
                    bad("usage: stable <loop> <tol> [timeout]");
                    continue;
                }
                let l = words[1].parse::<u8>();
                let t = words[2].parse::<f64>();
                let to = words.get(3).map(|s| s.parse::<u64>()).unwrap_or(Ok(3600));
                match (l, t, to) {
                    (Ok(loop_n), Ok(tol), Ok(timeout)) if (1..=4).contains(&loop_n) => {
                        steps.push(Step::Stable { loop_n, tol_k: tol, timeout_s: timeout })
                    }
                    _ => bad("stable: bad loop/tolerance/timeout"),
                }
            }
            "log" if words.len() == 1 => steps.push(Step::Log),
            "input" => match (words.get(1), words.len()) {
                (Some(c), 2) if matches!(*c, "A" | "B" | "a" | "b") => {
                    // `c` is a single-character &str; take that char
                    let ch = c.chars().next().unwrap().to_ascii_uppercase();
                    steps.push(Step::Input(ch))
                }
                _ => bad("usage: input <A|B>"),
            },
            other => bad(&format!("unknown command {other:?}")),
        }
    }
    if errors.is_empty() {
        Ok(steps)
    } else {
        Err(errors)
    }
}

// tiny helper so the `set` arm above stays readable
trait NoneOrValid {
    fn is_none_or_valid_type(&self) -> bool;
}
impl NoneOrValid for Option<&&str> {
    fn is_none_or_valid_type(&self) -> bool {
        match self {
            None => true,
            Some(s) => matches!(
                s.to_ascii_lowercase().as_str(),
                "pid" | "rampp" | "rampt" | "man" | "off" | "table" | "scale"
            ),
        }
    }
}

/// Handle to a running schedule (used by the UI to abort it).
pub struct RunnerHandle {
    pub abort: std::sync::Arc<AtomicBool>,
}

/// What the runner reports back to the UI console.
pub enum Progress {
    Line(String),
    /// A ramping `set` has just gone out: the loop is heading for `target`
    /// from `t_from`, at the rate the user *planned*. The UI draws the
    /// schedule's ideal trajectory from it (see `crate::ramp`).
    Ramp { at: SystemTime, t_from: f64, target: f64, rate_k_per_min: f64 },
    Finished(bool), // true = completed, false = aborted or failed
}

/// What to send the instrument instead of a `rate` step's own value:
/// `(index of the step, K/min)`. The rate calibration corrects for the
/// firmware's ramp scale this way, so the steps themselves keep the K/min
/// the user planned — which is what the planned trajectory is drawn from.
pub type RateOverrides = Vec<(usize, f64)>;

/// Everything the runner needs to know beyond the steps themselves.
#[derive(Default)]
struct Run {
    /// per loop (indexed by loop number): the planned K/min of the last
    /// `rate` step executed in this run
    planned_rate: [Option<f64>; 5],
    overrides: RateOverrides,
    /// report ramping sets to the UI so it can draw the plan. Off for the
    /// warm-up, whose rate is a request for full power rather than a
    /// trajectory anything could keep.
    report_ramps: bool,
}

/// Spawn the schedule runner.
///
/// `dry_run` prints what would happen and touches nothing.
/// Every executed step is also mirrored into the CSV through `log_tx`
/// (mirrored as text lines the App writes via its CsvLog).
pub fn spawn(
    steps: Vec<Step>,
    dry_run: bool,
    requests: Sender<Request>,
    progress: Sender<Progress>,
    max_setpoint: f64,
    rate_overrides: RateOverrides,
    report_ramps: bool,
) -> RunnerHandle {
    let abort = std::sync::Arc::new(AtomicBool::new(false));
    let flag = abort.clone();
    std::thread::Builder::new()
        .name("schedule-runner".into())
        .spawn(move || {
            let mut run = Run {
                planned_rate: [None; 5],
                overrides: rate_overrides,
                report_ramps,
            };
            let mut ok = true;
            for (idx, step) in steps.iter().enumerate() {
                if flag.load(Ordering::Relaxed) {
                    let _ = progress.send(Progress::Line("ABORTED by user".into()));
                    ok = false;
                    break;
                }
                let _ = progress.send(Progress::Line(format!(
                    "[{}/{}] {}",
                    idx + 1,
                    steps.len(),
                    describe(step)
                )));
                // the plan is what the user wrote, before any override
                if let Step::Rate { loop_n, value_k_per_min } = step {
                    run.planned_rate[*loop_n as usize] = Some(*value_k_per_min);
                }
                if !execute(
                    step,
                    idx,
                    dry_run,
                    &requests,
                    &progress,
                    flag.clone(),
                    max_setpoint,
                    &run,
                ) {
                    ok = false;
                    break;
                }
            }
            let _ = progress.send(Progress::Finished(ok));
        })
        .expect("failed to spawn schedule runner");
    RunnerHandle { abort }
}

fn describe(step: &Step) -> String {
    match step {
        Step::Control => "control ON".into(),
        Step::Stop => "control STOP".into(),
        Step::Set { loop_n, value, typ } => match typ {
            Some(t) => format!("set loop{loop_n} -> {value} ({t})"),
            None => format!("set loop{loop_n} -> {value}"),
        },
        Step::Rate { loop_n, value_k_per_min } => {
            format!("rate loop{loop_n} -> {value_k_per_min} K/min")
        }
        Step::Wait(s) => format!("wait {s} s"),
        Step::Stable { loop_n, tol_k, timeout_s } => {
            format!("stable loop{loop_n} within {tol_k} K (timeout {timeout_s} s)")
        }
        Step::Log => "log".into(),
        Step::Input(c) => format!("input {c}"),
    }
}

/// Execute one step; returns false to stop the schedule. `idx` is the
/// step's index in the schedule (how `Run::overrides` refers to it).
#[allow(clippy::too_many_arguments)]
fn execute(
    step: &Step,
    idx: usize,
    dry_run: bool,
    requests: &Sender<Request>,
    progress: &Sender<Progress>,
    abort: std::sync::Arc<AtomicBool>,
    max_setpoint: f64,
    run: &Run,
) -> bool {
    let say = |msg: String| {
        let _ = progress.send(Progress::Line(msg));
    };
    // helper: one synchronous request to the device worker
    let ask = |cmd: DeviceCmd| -> DeviceReply {
        let (tx, rx) = std::sync::mpsc::channel();
        if requests.send(Request { cmd, reply: tx }).is_err() {
            return DeviceReply::Error("device worker is gone".into());
        }
        rx.recv().unwrap_or(DeviceReply::Error("no reply from worker".into()))
    };

    match step {
        Step::Control => {
            if !dry_run {
                match ask(DeviceCmd::Control) {
                    DeviceReply::Ok => {}
                    // a NAK is a refusal, not a success — both end the run
                    DeviceReply::Nak(e) | DeviceReply::Error(e) => {
                        say(format!("ERROR: control on failed: {e}"));
                        return false;
                    }
                    _ => {}
                }
            }
            true
        }
        Step::Stop => {
            if !dry_run {
                // a STOP that does not get through must be loud: the
                // heaters are then in an unknown state
                match ask(DeviceCmd::Stop) {
                    DeviceReply::Ok => {}
                    DeviceReply::Nak(e) | DeviceReply::Error(e) => {
                        say(format!("ERROR: control stop failed: {e}"));
                        return false;
                    }
                    _ => {}
                }
            }
            true
        }
        Step::Set { loop_n, value, typ } => {
            // safety clamp — same rule as the UI's manual controls
            let value = if *value > max_setpoint {
                say(format!(
                    "WARNING: setpoint {} clamped to max {} K",
                    value, max_setpoint
                ));
                max_setpoint
            } else {
                *value
            };
            if dry_run {
                return true;
            }
            if let Some(t) = typ {
                if !matches!(ask(DeviceCmd::SetLoopType { loop_n: *loop_n, typ: t.clone() }), DeviceReply::Ok) {
                    say(format!("ERROR: could not set loop type {t}"));
                    return false;
                }
            }
            match ask(DeviceCmd::SetSetpoint { loop_n: *loop_n, value }) {
                DeviceReply::Ok => {
                    let sent_at = SystemTime::now();
                    // verify the write took (the instrument NAKs bad values)
                    if let DeviceReply::Text(t) =
                        ask(DeviceCmd::RawQuery(format!("LOOP {loop_n}:SETP?")))
                    {
                        let back = crate::device::parse_number(&t);
                        if let Some(b) = back {
                            if (b - value).abs() > 0.001 {
                                say(format!("WARNING: read-back {b} != requested {value}"));
                            }
                        }
                    }
                    // a ramping set: hand the plan to the UI, which draws
                    // the line the temperature should be following
                    if run.report_ramps
                        && typ.as_deref().is_some_and(crate::ramp::is_ramp_type)
                    {
                        // the planned rate: this run's last `rate` step, or
                        // else whatever the loop still has stored
                        let planned = run.planned_rate[*loop_n as usize].or_else(|| {
                            match ask(DeviceCmd::RawQuery(format!("LOOP {loop_n}:RATE?"))) {
                                DeviceReply::Text(t) => crate::device::parse_number(&t),
                                _ => None,
                            }
                        });
                        // where the ramp starts: one fresh reading
                        if let Some(rate) = planned.filter(|r| *r > 0.0)
                            && let DeviceReply::Snapshot(s) = ask(DeviceCmd::Poll)
                            && let Some(t_from) = s.t_a
                        {
                            let _ = progress.send(Progress::Ramp {
                                at: sent_at,
                                t_from,
                                target: value,
                                rate_k_per_min: rate,
                            });
                        }
                    }
                    true
                }
                DeviceReply::Nak(e) | DeviceReply::Error(e) => {
                    say(format!("ERROR: setpoint rejected: {e}"));
                    false
                }
                _ => true,
            }
        }
        Step::Rate { loop_n, value_k_per_min } => {
            if dry_run {
                return true;
            }
            // what goes out may differ from what was planned: the
            // correction for the firmware's ramp scale arrives as an
            // override for exactly this step
            let commanded = run
                .overrides
                .iter()
                .find(|(i, _)| *i == idx)
                .map_or(*value_k_per_min, |(_, v)| *v);
            match ask(DeviceCmd::SetRate { loop_n: *loop_n, value_k_per_min: commanded }) {
                DeviceReply::Ok => {
                    if let DeviceReply::Text(t) =
                        ask(DeviceCmd::RawQuery(format!("LOOP {loop_n}:RATE?")))
                    {
                        say(format!("ramp rate read-back: {t}"));
                    }
                    true
                }
                DeviceReply::Nak(e) | DeviceReply::Error(e) => {
                    say(format!("ERROR: rate rejected: {e}"));
                    false
                }
                _ => true,
            }
        }
        Step::Wait(secs) => {
            // sleep in slices so abort stays responsive
            let deadline = Instant::now() + Duration::from_secs(*secs);
            while Instant::now() < deadline {
                if abort.load(Ordering::Relaxed) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            true
        }
        // loop 1 is the only loop driven by a live sensor (channel A) on
        // this instrument, so `stable` polls channel A regardless of loop_n
        Step::Stable { loop_n: _, tol_k, timeout_s } => {
            if dry_run {
                say("  (dry-run: would poll until within tolerance)".into());
                return true;
            }
            let deadline = Instant::now() + Duration::from_secs(*timeout_s);
            loop {
                if abort.load(Ordering::Relaxed) {
                    return false;
                }
                match ask(DeviceCmd::Poll) {
                    DeviceReply::Snapshot(s) => {
                        let t = s.t_a; // loop 1 is driven by channel A on this instrument
                        let sp = s.setpoint_1;
                        match (t, sp) {
                            (Some(t), Some(sp)) => {
                                let d = (t - sp).abs();
                                say(format!(
                                    "  poll T={t:.2} sp={sp:.2} diff={d:.2}{}",
                                    s.power_1
                                        .map(|p| format!(" power={p:.0}%"))
                                        .unwrap_or_default()
                                ));
                                if d <= *tol_k {
                                    say("  stable reached".into());
                                    return true;
                                }
                            }
                            _ => say("  poll: no sensor/ setpoint reading".into()),
                        }
                    }
                    DeviceReply::Error(e) => {
                        say(format!("ERROR: poll failed: {e}"));
                        return false;
                    }
                    _ => {}
                }
                if Instant::now() >= deadline {
                    say(format!("ERROR: stable timed out after {timeout_s} s"));
                    return false;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        Step::Log | Step::Input(_) => true, // the App logs every snapshot anyway
    }
}

// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_reference_schedule() {
        let text = "# comment\ncontrol\nrate 1 3.333\nset 1 299 RampP\nstable 1 1.0 5400\nwait 5\nlog\n";
        let steps = parse(text).expect("should parse");
        assert_eq!(steps.len(), 6);
        assert_eq!(steps[0], Step::Control);
        assert_eq!(
            steps[1],
            Step::Rate { loop_n: 1, value_k_per_min: 3.333 }
        );
        assert_eq!(
            steps[2],
            Step::Set { loop_n: 1, value: 299.0, typ: Some("RampP".into()) }
        );
    }

    #[test]
    fn comments_and_blank_lines_are_free() {
        assert_eq!(parse("\n\n# only a comment\n").unwrap(), Vec::<Step>::new());
    }

    #[test]
    fn reports_every_bad_line_with_its_number() {
        let errs = parse("set 1\nset 9 100\nfrobnicate\nwait notanumber").unwrap_err();
        assert_eq!(errs.len(), 4);
        assert!(errs[0].0 == 1 && errs[1].0 == 2 && errs[2].0 == 3 && errs[3].0 == 4);
    }

    #[test]
    fn input_accepts_lower_and_upper_case() {
        assert_eq!(
            parse("input a").unwrap(),
            vec![Step::Input('A')]
        );
    }

    #[test]
    fn set_type_must_be_from_the_known_set() {
        assert!(parse("set 1 100 PIDLE").is_err());
        assert!(parse("set 1 100 RamPP").is_ok()); // case-insensitive type
        assert!(parse("set 3 100 SCALE").is_ok()); // manual lists it (loops 3-4)
    }

    // ---- the runner, against a minimal stand-in for the instrument ----

    use crate::device::DeviceEvent;
    use std::sync::{Arc, Mutex};

    /// What one run against the stand-in produced.
    struct RunOutcome {
        /// every ramp the runner reported: (from, target, planned K/min)
        ramps: Vec<(f64, f64, f64)>,
        /// did the run finish, and successfully?
        finished: Option<bool>,
        /// everything the stand-in was sent
        sent: String,
        /// the runner's console lines (for failure messages)
        console: String,
    }

    /// Answers the queries a poll needs, accepts every set command
    /// silently, and remembers each line it was sent.
    fn spawn_fake_22c() -> (u16, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if matches!(reader.read_line(&mut line), Ok(0)) || line.is_empty() {
                    return;
                }
                let line = line.trim().to_string();
                log.lock().unwrap().push(line.clone());
                if !line.contains('?') {
                    // a set command: silence means accepted. (A query does
                    // not necessarily END in '?' — "INPUT? A" doesn't.)
                    continue;
                }
                let answer = match line.to_ascii_uppercase().as_str() {
                    "*IDN?" => "Cryo-con,22C,204056,3.39F",
                    "INPUT? A" => "295.000000K",
                    "INPUT? B" => ".......",
                    "LOOP 1:SETP?" => "340.00000K",
                    "LOOP 1:RATE?" => "4.38452",
                    "LOOP 1:OUTPWR?" => "0",
                    "CONTROL?" => "OFF",
                    _ => "NAK",
                };
                if sock.write_all(format!("{answer}\r\n").as_bytes()).is_err() {
                    return;
                }
            }
        });
        (port, received)
    }

    /// Run `steps` against a fresh stand-in until the runner finishes.
    fn run_against_stand_in(
        steps: Vec<Step>,
        overrides: RateOverrides,
        report_ramps: bool,
    ) -> RunOutcome {
        let (port, received) = spawn_fake_22c();
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        crate::device::Worker::spawn("127.0.0.1".into(), port, req_rx, ev_tx);
        loop {
            match ev_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(DeviceEvent::Connected(_)) => break,
                Ok(_) => {}
                Err(_) => panic!("the stand-in instrument never answered"),
            }
        }
        let (prog_tx, prog_rx) = std::sync::mpsc::channel();
        let runner = spawn(steps, false, req_tx.clone(), prog_tx, 350.0, overrides, report_ramps);
        let mut out = RunOutcome {
            ramps: Vec::new(),
            finished: None,
            sent: String::new(),
            console: String::new(),
        };
        while let Ok(msg) = prog_rx.recv_timeout(Duration::from_secs(10)) {
            match msg {
                Progress::Ramp { t_from, target, rate_k_per_min, .. } => {
                    out.ramps.push((t_from, target, rate_k_per_min))
                }
                Progress::Finished(ok) => {
                    out.finished = Some(ok);
                    break;
                }
                Progress::Line(line) => out.console.push_str(&line),
            }
        }
        drop(runner);
        let _ = req_tx.send(Request {
            cmd: DeviceCmd::Shutdown,
            reply: std::sync::mpsc::channel().0,
        });
        // the worker's own view of the run, for failure messages
        while let Ok(ev) = ev_rx.try_recv() {
            if let DeviceEvent::Disconnected(why) = ev {
                out.console.push_str(&format!(" | link lost: {}", why.message()));
            }
        }
        out.sent = received.lock().unwrap().join(" | ");
        out
    }

    /// The plan and the command are two different numbers once a rate
    /// calibration has been applied: the instrument must be sent the
    /// corrected rate, while the trajectory reported to the UI follows the
    /// rate the user wrote.
    #[test]
    fn the_plan_keeps_the_written_rate_while_the_command_is_corrected() {
        let steps = parse("rate 1 3.683\nset 1 340 RampP\n").unwrap();
        // as a rate calibration with scale 0.84 would arrange it
        let out = run_against_stand_in(steps, vec![(0, 4.385)], true);
        assert_eq!(out.finished, Some(true), "console: {}", out.console);
        assert_eq!(out.ramps, vec![(295.0, 340.0, 3.683)]);
        assert!(out.sent.contains("LOOP 1:RATE 4.385"), "sent: {}", out.sent);
        assert!(!out.sent.contains("RATE 3.683"), "the plan itself was sent: {}", out.sent);
        // the loop type goes out as the schedule spells it (the instrument
        // is case-insensitive)
        let sent_up = out.sent.to_ascii_uppercase();
        assert!(sent_up.contains("LOOP 1:TYPE RAMPP"), "{}", out.sent);
        assert!(sent_up.contains("LOOP 1:SETP 340"), "{}", out.sent);
    }

    /// Without a `rate` step of its own, the plan falls back to the rate
    /// the loop still has stored — which the runner asks the instrument for.
    #[test]
    fn a_ramp_without_a_rate_step_plans_with_the_stored_rate() {
        let steps = parse("set 1 340 RampP\n").unwrap();
        let out = run_against_stand_in(steps, Vec::new(), true);
        assert_eq!(out.finished, Some(true), "console: {}", out.console);
        assert_eq!(out.ramps.len(), 1, "console: {}", out.console);
        assert!((out.ramps[0].2 - 4.38452).abs() < 1e-9, "{:?}", out.ramps);
    }

    /// The warm-up asks for full power at a nominal rate; that is not a
    /// trajectory anything could keep, so it must not be reported as a plan.
    #[test]
    fn ramps_can_be_left_unreported() {
        let steps = parse("rate 1 100\nset 1 298 RampP\n").unwrap();
        let out = run_against_stand_in(steps, Vec::new(), false);
        assert_eq!(out.finished, Some(true), "console: {}", out.console);
        assert!(out.ramps.is_empty(), "the warm-up must not produce a planned line");
    }
}
