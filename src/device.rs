//! Device protocol layer for the Cryo-con Model 22C.
//!
//! The instrument speaks a small ASCII command language over a raw TCP
//! socket (default port 5000): you send a line terminated with CRLF, and
//! queries (commands containing '?') answer with one CRLF-terminated line.
//! Set commands usually answer nothing; unknown commands answer "NAK".
//!
//! All of this was verified against a real 22C (firmware 3.39F) and against
//! `mock_cryocon.py`, an offline simulator used for development.
//!
//! Architecture: one [`Worker`] thread *owns* the TCP connection. Everyone
//! else (UI, schedule runner) talks to it through channels:
//!
//!   UI / runner --Request--> [Worker thread] --DeviceEvent--> UI
//!
//! A [`Request`] carries its own one-shot reply channel, so callers can
//! block for an answer without any shared mutable state. The worker also
//! polls the instrument once per second when idle and publishes a
//! [`Snapshot`] — this is what the live view shows.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

/// A command for the instrument (plus the reply channel for its answer).
pub struct Request {
    pub cmd: DeviceCmd,
    pub reply: Sender<DeviceReply>,
}

#[derive(Clone, Debug)]
pub enum DeviceCmd {
    /// stop the worker thread entirely (app is disconnecting)
    Shutdown,
    /// read everything we display (inputs, setpoint, rate, heater power)
    Poll,
    /// arbitrary raw query line (used rarely; e.g. "*IDN?")
    RawQuery(String),
    SetSetpoint { loop_n: u8, value: f64 },
    SetLoopType { loop_n: u8, typ: String },
    SetRate { loop_n: u8, value_k_per_min: f64 },
    Control,
    Stop,
}

#[derive(Clone, Debug)]
pub enum DeviceReply {
    /// answer to a poll
    Snapshot(Snapshot),
    /// query answered with text (e.g. "*IDN?" -> "Cryo-con,22C,...")
    Text(String),
    /// set command accepted (or at least not rejected)
    Ok,
    /// instrument explicitly rejected the command ("NAK")
    Nak(String),
    /// transport-level failure (not connected, timeout, ...)
    Error(String),
}

/// One periodic reading of everything we care about.
/// `None` fields mean "no answer" — for channel B that is the normal
/// "no sensor connected" case, which the instrument reports as ".......".
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// when the temperature reading was taken. The reading's OWN time,
    /// taken in the worker: logs and charts must use it, never the moment
    /// the reading happens to be displayed or written (the UI thread can
    /// be held up for minutes — see `platform::Awake`).
    pub at: SystemTime,
    pub t_a: Option<f64>,
    pub t_b: Option<f64>,
    pub setpoint_1: Option<f64>,
    pub rate_1: Option<f64>,
    pub power_1: Option<f64>,
    /// Loop-control state as the *instrument* reports it (CONTROL? query,
    /// documented in AB015). None = query not answered (older firmware);
    /// the app falls back to tracking its own commands in that case.
    pub control_on: Option<bool>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            at: SystemTime::now(),
            t_a: None,
            t_b: None,
            setpoint_1: None,
            rate_1: None,
            power_1: None,
            control_on: None,
        }
    }
}

/// Why there is no link to the instrument — typed, so the UI can say the
/// right thing for each case instead of one blanket "connection failed".
///
/// Every case below was met for real while setting up the 2026-12-04
/// session; the remarks are what told them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// nothing answered the TCP handshake at `addr` (unreachable, refused,
    /// or timed out — `why` says which, in the OS's words). Typical cause:
    /// this Mac has no address on the instrument's LAN, so the packets
    /// leave through Wi-Fi/VPN instead of Ethernet.
    Unreachable { addr: String, why: String },
    /// the TCP handshake completed, but `*IDN?` stayed unanswered. Either
    /// whatever accepted is not the controller (a proxy/VPN in TUN mode
    /// accepts every connection locally; so does some other host with the
    /// same address), or the 22C's single TCP session is still held by a
    /// previous client — the controller's front panel tells which: its
    /// Network Config menu lists the last command received, and it stays
    /// blank when nothing arrived.
    Silent { addr: String, detail: String },
    /// the peer accepted and then closed/reset the connection: not a
    /// Cryo-con on that address.
    Closed { addr: String, detail: String },
    /// a live link stopped answering mid-session (cable pulled, controller
    /// off, a wedged TCP session): the controller's own state is now
    /// unknown.
    Lost { detail: String },
}

impl LinkError {
    /// The address involved, for the cases that have one.
    pub fn addr(&self) -> Option<&str> {
        match self {
            LinkError::Unreachable { addr, .. }
            | LinkError::Silent { addr, .. }
            | LinkError::Closed { addr, .. } => Some(addr),
            LinkError::Lost { .. } => None,
        }
    }

    /// One line for the console / banner: what happened, and the check
    /// that tells the cases apart.
    pub fn message(&self) -> String {
        match self {
            LinkError::Unreachable { addr, why } => format!(
                "cannot reach {addr} ({why}) — is this Mac on the controller's \
                 LAN with a 192.168.1.x address on its Ethernet adapter, and is \
                 a VPN/proxy off?"
            ),
            LinkError::Silent { addr, detail } => format!(
                "{addr} accepted the TCP connection but gave no answer to *IDN? \
                 ({detail}) — either a VPN/proxy or another device answered \
                 instead of the controller, or the 22C's single TCP session is \
                 still held by a previous client. Check the 22C front panel \
                 (System > Network Config): a blank 'last command' line means \
                 nothing arrived — power-cycle the controller and connect one \
                 client at a time."
            ),
            LinkError::Closed { addr, detail } => format!(
                "{addr} accepted the TCP connection and then closed it ({detail}) \
                 — not a Cryo-con on this address; check the IP and any VPN/proxy"
            ),
            LinkError::Lost { detail } => {
                format!("the instrument stopped answering ({detail})")
            }
        }
    }

    /// A short comma-free tag for the CSV event column.
    pub fn tag(&self) -> &'static str {
        match self {
            LinkError::Unreachable { .. } => "unreachable",
            LinkError::Silent { .. } => "no answer from the instrument",
            LinkError::Closed { .. } => "connection closed by peer",
            LinkError::Lost { .. } => "instrument stopped answering",
        }
    }
}

/// Events the worker pushes to the UI unprompted.
#[derive(Clone, Debug)]
pub enum DeviceEvent {
    /// the instrument answered *IDN? — carries that text. Sent only after
    /// a verified handshake: a bare TCP accept is not a connection.
    Connected(String),
    /// there is no usable link — carries why. Sent for every failed
    /// connect attempt as well as for a live link dying; the worker keeps
    /// retrying.
    Disconnected(LinkError),
    Snapshot(Snapshot),
}

// --------------------------------------------------------------------------
// protocol parsing helpers (unit-tested below)
// --------------------------------------------------------------------------

/// Parse a numeric instrument answer.
///
/// Real answers look like `"299.000000K"`, `" 25.000000"`, `"62.391110"`.
/// A sensor with nothing connected answers `"......."` — that is *not* a
/// number and must never become one (a missing sensor reading "stable"
/// was an actual bug class in the bash predecessor).
pub fn parse_number(s: &str) -> Option<f64> {
    // strip whitespace and a trailing K/k unit, then require a real number
    let cleaned: String = s
        .trim()
        .trim_end_matches(['K', 'k'])
        .trim()
        .chars()
        .collect();
    // reject dot-fillers and anything else non-numeric in one step
    if cleaned.is_empty()
        || !cleaned
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
    {
        return None;
    }
    cleaned.parse::<f64>().ok()
}

/// The instrument's negative acknowledgement for unknown commands.
pub fn is_nak(s: &str) -> bool {
    s.trim().eq_ignore_ascii_case("nak")
}

/// Parse a CONTROL? answer ("ON" / "OFF", upper-case per the docs).
pub fn parse_on_off(s: &str) -> Option<bool> {
    match s.trim().to_ascii_uppercase().as_str() {
        "ON" => Some(true),
        "OFF" => Some(false),
        _ => None, // includes NAK from firmware without the query
    }
}

// --------------------------------------------------------------------------
// the worker
// --------------------------------------------------------------------------

pub struct Worker;

impl Worker {
    /// Spawn the worker thread. It immediately tries to connect to
    /// `host:port` and keeps retrying (2 s backoff) until it succeeds or
    /// receives [`DeviceCmd::Shutdown`].
    pub fn spawn(
        host: String,
        port: u16,
        requests: Receiver<Request>,
        events: Sender<DeviceEvent>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::Builder::new()
            .name("device-worker".into())
            .spawn(move || {
                let addr = format!("{host}:{port}");
                let mut backoff = Instant::now();
                let mut conn: Option<Connection> = None;

                loop {
                    // ---- try to (re)connect while we have none ----------
                    if conn.is_none() {
                        // serve shutdown even while offline
                        match requests.recv_timeout(Duration::from_millis(200)) {
                            Ok(req) if matches!(req.cmd, DeviceCmd::Shutdown) => return,
                            Ok(req) => {
                                let _ = req.reply.send(DeviceReply::Error(
                                    "not connected".into(),
                                ));
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                        if Instant::now() >= backoff {
                            match Connection::connect(&addr) {
                                Ok((c, idn)) => {
                                    let _ =
                                        events.send(DeviceEvent::Connected(idn));
                                    conn = Some(c);
                                }
                                Err(reason) => {
                                    // every failed attempt is reported — the
                                    // lamp must never look connected while
                                    // the instrument is not answering
                                    let _ = events
                                        .send(DeviceEvent::Disconnected(reason));
                                    backoff = Instant::now() + Duration::from_secs(2)
                                }
                            }
                        }
                        continue;
                    }
                    // ---- connected: serve requests + poll ----------------
                    let mut c = conn.take().unwrap();
                    let mut last_poll = Instant::now() - Duration::from_secs(10);
                    'connected: loop {
                        // handle pending requests first (up to 100 ms wait)
                        match requests.recv_timeout(Duration::from_millis(100)) {
                            Ok(req) if matches!(req.cmd, DeviceCmd::Shutdown) => return,
                            Ok(req) => {
                                if !c.serve(req, &events) {
                                    // serve() has already said why
                                    break 'connected;
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                        // poll once per second, measured from the START of
                        // the previous poll. (It used to be measured from
                        // its end, and six queries take ~0.6 s on a real
                        // 22C — so "once per second" was really every 1.6 s,
                        // which is what the first logs showed.)
                        if last_poll.elapsed() >= Duration::from_secs(1) {
                            last_poll = Instant::now();
                            match c.poll(&events) {
                                Ok(()) => {}
                                Err(e) => {
                                    let _ = events.send(DeviceEvent::Disconnected(e));
                                    break 'connected;
                                }
                            }
                        }
                    }
                    conn = None;
                    backoff = Instant::now() + Duration::from_secs(2);
                }
            })
            .expect("failed to spawn device worker thread")
    }
}

// --------------------------------------------------------------------------

/// How long the TCP handshake may take. A plain `connect` to an
/// unreachable address sits in the kernel's SYN retries for well over a
/// minute on macOS — during which the worker could not even serve a
/// shutdown.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// how long a query waits for its answer line
const QUERY_WAIT_MS: u64 = 2000;
/// how long a set command is watched for a NAK (silence means accepted)
const SET_WAIT_MS: u64 = 400;
/// `read_line`'s error text for EOF — the peer closed the socket
const INSTRUMENT_CLOSED: &str = "instrument closed the connection";

/// An open connection plus its read/write halves.
struct Connection {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Connection {
    /// Open the socket AND make the instrument identify itself; returns
    /// the connection together with its `*IDN?` answer.
    ///
    /// A finished TCP handshake proves nothing about *who* accepted it: a
    /// proxy accepting on the instrument's behalf, another host with the
    /// same address, or a 22C whose single TCP session a previous client
    /// still holds — all complete the handshake and then say nothing. So
    /// `*IDN?` must be answered before this returns `Ok`. (A session on
    /// 2026-12-04 showed a green lamp, `connected: ` with an empty IDN and
    /// three minutes of empty polls while the controller's own "last
    /// command received" line stayed blank: it had got nothing at all.)
    fn connect(addr: &str) -> Result<(Self, String), LinkError> {
        // resolve first, so the handshake can be bounded (see
        // CONNECT_TIMEOUT)
        let unreachable = |why: String| LinkError::Unreachable {
            addr: addr.to_string(),
            why,
        };
        let sock_addr = addr
            .to_socket_addrs()
            .map_err(|e| unreachable(e.to_string()))?
            .next()
            .ok_or_else(|| unreachable("no address".into()))?;
        let stream = TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT)
            .map_err(|e| unreachable(e.to_string()))?;
        stream
            .set_nodelay(true)
            .map_err(|e| unreachable(e.to_string()))?;
        let reader = BufReader::new(
            stream
                .try_clone()
                .map_err(|e| unreachable(e.to_string()))?,
        );
        let mut c = Self {
            writer: stream,
            reader,
        };
        let idn = match c.try_query("*IDN?") {
            Ok(Some(line)) => line,
            // silence: a wedged session, or a stand-in that accepted
            Ok(None) => {
                return Err(LinkError::Silent {
                    addr: addr.to_string(),
                    detail: format!("no answer within {QUERY_WAIT_MS} ms"),
                })
            }
            // closed / reset / unwritable: not the instrument
            Err(detail) => {
                return Err(LinkError::Closed {
                    addr: addr.to_string(),
                    detail,
                })
            }
        };
        if idn.trim().is_empty() {
            return Err(LinkError::Closed {
                addr: addr.to_string(),
                detail: "answered *IDN? with an empty line".into(),
            });
        }
        Ok((c, idn))
    }

    /// Send one command line. Safe on its own; IO errors bubble up.
    fn send(&mut self, line: &str) -> Result<(), String> {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .map_err(|e| e.to_string())
    }

    /// Read one answer line. `wait_ms` is how long we'll block for an
    /// answer: generous for queries, short for set commands (which usually
    /// answer nothing at all, so a timeout simply means "accepted").
    ///
    /// A timeout is `Ok(None)` — the instrument may just be busy. The peer
    /// *closing* the socket is an error instead: that link is gone, and
    /// whatever is sent next would only vanish into it.
    fn read_line(&mut self, wait_ms: u64) -> Result<Option<String>, String> {
        self.writer
            .set_read_timeout(Some(Duration::from_millis(wait_ms)))
            .map_err(|e| e.to_string())?;
        let mut buf = String::new();
        match self.reader.read_line(&mut buf) {
            Ok(0) => Err(INSTRUMENT_CLOSED.into()),
            Ok(_) => Ok(Some(buf.trim_end_matches(['\r', '\n']).to_string())),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Perform a query (expects one answer line).
    fn query(&mut self, q: &str) -> Result<String, String> {
        match self.try_query(q)? {
            Some(line) => Ok(line),
            None => Err(format!("no answer to {q:?} within {QUERY_WAIT_MS} ms")),
        }
    }

    /// A query that reports *silence* as `Ok(None)` — the handshake uses
    /// it to tell a wedged session (nothing comes back) from a peer that
    /// is simply not the instrument (it closes or resets the socket).
    fn try_query(&mut self, q: &str) -> Result<Option<String>, String> {
        self.send(q).map_err(|e| format!("sending {q:?}: {e}"))?;
        self.read_line(QUERY_WAIT_MS)
            .map_err(|e| format!("{q:?}: {e}"))
    }

    /// Perform a set command (no answer expected; NAK is an error).
    fn set(&mut self, cmd: &str) -> Result<(), String> {
        self.send(cmd).map_err(|e| format!("sending {cmd:?}: {e}"))?;
        match self.read_line(SET_WAIT_MS)? {
            None => Ok(()), // silence = accepted, as on the real box
            Some(line) if is_nak(&line) => Err(format!("instrument rejected {cmd:?}")),
            Some(_) => Ok(()), // some firmwares echo *something*; accept
        }
    }

    /// Poll everything the live view needs; emits a Snapshot event.
    /// `Err` = the instrument stopped answering: the caller drops the link.
    /// (A failing poll used to be swallowed — a dead socket then looked
    /// connected for the rest of the session.)
    fn poll(&mut self, events: &Sender<DeviceEvent>) -> Result<(), LinkError> {
        let snap = self
            .poll_snapshot()
            .map_err(|detail| LinkError::Lost { detail })?;
        let _ = events.send(DeviceEvent::Snapshot(snap));
        Ok(())
    }

    /// One reading of everything we display. `Err` carries the first query
    /// that got no answer line — the link is not usable. A sensor that
    /// answers "......." is *not* an error: it is a `None` field.
    fn poll_snapshot(&mut self) -> Result<Snapshot, String> {
        let t_a = parse_number(&self.query("INPUT? A")?);
        // the reading's own time: taken the moment the temperature is in,
        // before the slower secondary queries (a poll is only complete
        // ~half a second later on a real 22C)
        let at = SystemTime::now();
        let t_b = parse_number(&self.query("INPUT? B")?);
        let setpoint_1 = parse_number(&self.query("LOOP 1:SETP?")?);
        let rate_1 = parse_number(&self.query("LOOP 1:RATE?")?);
        let power_1 = parse_number(&self.query("LOOP 1:OUTPWR?")?);
        // CONTROL? is a documented query, but a firmware without it must
        // not lose the link over it: whatever comes back (a NAK, nothing)
        // simply leaves the state unknown
        let control_on = self.query("CONTROL?").ok().and_then(|s| parse_on_off(&s));
        Ok(Snapshot {
            at,
            t_a,
            t_b,
            setpoint_1,
            rate_1,
            power_1,
            control_on,
        })
    }

    /// Answer one request from the UI / schedule runner.
    /// Returns false when the connection is dead and must be dropped (the
    /// reason has been sent to the UI as well as to the requester).
    /// A set command the *instrument* refuses with NAK keeps the link — it
    /// is alive and merely said no; one that fails on the wire does not.
    fn serve(&mut self, req: Request, events: &Sender<DeviceEvent>) -> bool {
        // the wire failed: tell the requester, and the UI that the link
        // is gone (the schedule's `stable` step sees the text, the lamp
        // sees the Lost)
        let lost = |events: &Sender<DeviceEvent>, detail: String| {
            let _ = events.send(DeviceEvent::Disconnected(LinkError::Lost {
                detail: detail.clone(),
            }));
            DeviceReply::Error(detail)
        };
        let (reply, keep) = match req.cmd {
            DeviceCmd::Shutdown => return false, // caller handles
            DeviceCmd::Poll => match self.poll_snapshot() {
                Ok(s) => (DeviceReply::Snapshot(s), true),
                Err(why) => (lost(events, why), false),
            },
            DeviceCmd::RawQuery(q) => match self.query(&q) {
                Ok(text) => (DeviceReply::Text(text), true),
                Err(e) => (lost(events, e), false),
            },
            DeviceCmd::SetSetpoint { loop_n, value } => {
                self.set_reply(events, format!("LOOP {loop_n}:SETP {value}"))
            }
            DeviceCmd::SetLoopType { loop_n, typ } => {
                self.set_reply(events, format!("LOOP {loop_n}:TYPE {typ}"))
            }
            DeviceCmd::SetRate { loop_n, value_k_per_min } => {
                self.set_reply(events, format!("LOOP {loop_n}:RATE {value_k_per_min}"))
            }
            DeviceCmd::Control => self.set_reply(events, "CONTROL".into()),
            DeviceCmd::Stop => self.set_reply(events, "STOP".into()),
        };
        let _ = req.reply.send(reply);
        keep
    }

    /// A set command's (reply, keep the link): NAK keeps it — the
    /// instrument is alive and merely refused. A transport failure drops
    /// it and is reported as a lost link.
    fn set_reply(&mut self, events: &Sender<DeviceEvent>, cmd: String) -> (DeviceReply, bool) {
        let reply = self.set(&cmd).into_reply();
        let keep = !matches!(reply, DeviceReply::Error(_));
        if !keep {
            if let DeviceReply::Error(detail) = &reply {
                let _ = events.send(DeviceEvent::Disconnected(LinkError::Lost {
                    detail: detail.clone(),
                }));
            }
        }
        (reply, keep)
    }
}

/// Small helper: turn a set()-style Result into a DeviceReply.
trait IntoReply {
    fn into_reply(self) -> DeviceReply;
}
impl IntoReply for Result<(), String> {
    fn into_reply(self) -> DeviceReply {
        match self {
            Ok(()) => DeviceReply::Ok,
            // an instrument NAK comes back with the command quoted in the
            // error string; separate the two cases for the UI's benefit
            Err(e) if e.starts_with("instrument rejected") => DeviceReply::Nak(e),
            Err(e) => DeviceReply::Error(e),
        }
    }
}

// --------------------------------------------------------------------------
// unit tests
// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_with_units_and_spaces() {
        assert_eq!(parse_number("299.000000K\r\n"), Some(299.0));
        assert_eq!(parse_number(" 25.000000 "), Some(25.0));
        assert_eq!(parse_number("62.391110"), Some(62.391110));
        assert_eq!(parse_number("PID  "), None);
    }

    #[test]
    fn missing_sensor_is_never_a_number() {
        // "......." means no sensor — it must not parse (not even as 0)
        assert_eq!(parse_number("......."), None);
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn nak_detection() {
        assert!(is_nak("NAK"));
        assert!(is_nak(" nak "));
        assert!(!is_nak("299.0"));
    }

    #[test]
    fn control_state_parsing() {
        assert_eq!(parse_on_off("ON"), Some(true));
        assert_eq!(parse_on_off(" off "), Some(false));
        assert_eq!(parse_on_off("NAK"), None); // firmware without the query
        assert_eq!(parse_on_off(""), None);
    }

    /// A peer that accepts the TCP connection and then says nothing must
    /// not pass as the instrument — the 22C with its single TCP session
    /// still held by a previous client behaves exactly like this (ping and
    /// the web page answer, port 5000 does not). Takes ~QUERY_WAIT_MS by
    /// construction.
    #[test]
    fn a_silent_tcp_peer_is_not_a_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (_held_open, _) = listener.accept().unwrap();
            let _ = release_rx.recv(); // stay silent until told otherwise
        });
        let outcome = Connection::connect(&addr);
        release_tx.send(()).unwrap();
        server.join().unwrap();
        // (.err().expect(): the Ok side holds a TcpStream, which has no
        // Debug, so expect_err() is not available here)
        match outcome.err().expect("a silent peer must not count as connected") {
            LinkError::Silent { addr: got, .. } => assert_eq!(got, addr),
            other => panic!("expected Silence, got {other:?}"),
        }
    }

    /// A peer that accepts and then closes the socket is a different
    /// story from a silent one: not a Cryo-con, rather than a wedged
    /// session — the message must say so.
    #[test]
    fn a_peer_closing_on_the_greeting_is_reported_as_closed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            drop(sock); // good-bye
        });
        match Connection::connect(&addr).err().expect("must not connect") {
            LinkError::Closed { addr: got, .. } => assert_eq!(got, addr),
            other => panic!("expected Closed, got {other:?}"),
        }
    }

    /// A peer that answers the greeting and then goes away must fail the
    /// very next poll — at once, not after a timeout, and not silently.
    #[test]
    fn a_peer_closing_after_the_handshake_fails_the_next_poll() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let _ = std::io::Read::read(&mut sock, &mut buf); // "*IDN?"
            std::io::Write::write_all(&mut sock, b"Cryo-con,22C,204056,3.39F\r\n")
                .unwrap();
            drop(sock); // and gone
        });
        let (mut c, idn) =
            Connection::connect(&addr).expect("the handshake itself is fine");
        assert!(idn.contains("22C"), "{idn}");
        let err = c.poll_snapshot().err().expect("the dead socket must fail");
        assert!(!err.contains("within"), "should fail at once, not time out: {err}");
        assert!(err.contains("INPUT? A"), "{err}");
    }

    #[test]
    fn link_errors_say_which_check_tells_them_apart() {
        let silent = LinkError::Silent {
            addr: "192.168.1.5:5000".into(),
            detail: "no answer within 2000 ms".into(),
        };
        let msg = silent.message();
        assert!(msg.contains("power-cycle"), "{msg}");
        assert!(msg.contains("front panel"), "{msg}");
        assert_eq!(silent.addr(), Some("192.168.1.5:5000"));

        let unreachable = LinkError::Unreachable {
            addr: "192.168.1.5:5000".into(),
            why: "Connection refused (os error 61)".into(),
        };
        let msg = unreachable.message();
        assert!(msg.contains("192.168.1.x"), "{msg}");
        assert!(msg.contains("Connection refused"), "{msg}");

        let lost = LinkError::Lost {
            detail: "no answer to \"INPUT? A\" within 2000 ms".into(),
        };
        assert!(lost.addr().is_none());
        assert!(lost.message().starts_with("the instrument stopped answering"), "{}", lost.message());
    }

    /// A healthy but slow 22C: every answer arrives `delay` late. The real
    /// instrument needs ~100 ms per query, i.e. ~0.6 s per six-query poll.
    fn spawn_slow_22c(delay: Duration) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            loop {
                let mut line = String::new();
                // EOF = the worker let go; the test is over
                if matches!(reader.read_line(&mut line), Ok(0)) || line.is_empty() {
                    return;
                }
                std::thread::sleep(delay);
                let answer = match line.trim().to_ascii_uppercase().as_str() {
                    "*IDN?" => "Cryo-con,22C,204056,3.39F",
                    "INPUT? A" => "295.000000K",
                    "INPUT? B" => ".......",
                    "LOOP 1:SETP?" => "298.00000K",
                    "LOOP 1:RATE?" => "25.00000",
                    "LOOP 1:OUTPWR?" => "0",
                    "CONTROL?" => "OFF",
                    _ => "NAK",
                };
                if sock
                    .write_all(format!("{answer}\r\n").as_bytes())
                    .is_err()
                {
                    return;
                }
            }
        });
        port
    }

    /// "Once per second" has to mean once per second on a slow instrument
    /// too: the next poll is due 1 s after the previous one *started*. It
    /// used to be due 1 s after it finished, which made the real cadence
    /// 1.6 s — the logs of every session showed it.
    #[test]
    fn polls_keep_a_one_second_cadence_on_a_slow_instrument() {
        let port = spawn_slow_22c(Duration::from_millis(100));
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        Worker::spawn("127.0.0.1".into(), port, req_rx, ev_tx);
        let mut stamps = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while stamps.len() < 6 && Instant::now() < deadline {
            if let Ok(DeviceEvent::Snapshot(s)) = ev_rx.recv_timeout(Duration::from_millis(500)) {
                stamps.push(s.at);
            }
        }
        let _ = req_tx.send(Request {
            cmd: DeviceCmd::Shutdown,
            reply: std::sync::mpsc::channel().0,
        });
        assert_eq!(stamps.len(), 6, "not enough polls in 15 s");
        let mut gaps: Vec<f64> = stamps
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).unwrap().as_secs_f64())
            .collect();
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = gaps[gaps.len() / 2];
        assert!(median < 1.35, "poll cadence {median:.2} s: {gaps:?}");
        assert!(median > 0.9, "faster than intended: {median:.2} s: {gaps:?}");
    }
}
